//! GigaMate Center (GPUI).
//!
//! Thin JSON-RPC client of `gigamate-core` over the same Unix socket framing
//! as `src/gigamate/ui/ipc_client.py` (`{"cmd": ...}\n`, reply on one line).
//!
//! Nav order: Overview(0) / System Power(1) / GPU(2) / Battery(3) /
//! Keyboard(4) / Automation(5) / Settings(6). System Power owns all
//! per-profile power tuning; GPU keeps the dGPU gate, USB-C budget and
//! V/F & clock tuning.

mod apps;
mod assets;
mod ipc;
mod jobs;
mod overlays;
mod pages;
mod single;
mod theme;
mod ui;
mod widgets;

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, ClickEvent, Context, Entity, FontWeight,
    SharedString, Window, WindowAppearance, WindowBounds, WindowControlArea,
    WindowDecorations, WindowOptions,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::slider::{SliderEvent, SliderState, SliderValue};

pub use theme::{Palette, ThemeTokens, Tone};

const NAV_ITEMS: [(&str, &str, &str); 7] = [
    ("overview", "Overview", "icons/overview.svg"),
    ("system_power", "System Power", "icons/system_power.svg"),
    ("gpu", "GPU", "icons/cpu_gpu.svg"),
    ("battery", "Battery", "icons/battery.svg"),
    ("keyboard", "Keyboard", "icons/keyboard.svg"),
    ("automation", "Automation", "icons/automation.svg"),
    ("settings", "Settings", "icons/settings.svg"),
];

pub struct CenterApp {
    pub selected: usize,
    pub pending_section: Option<String>,
    pub highlight_section: Option<(String, Instant)>,
    pub core_status: SharedString,
    pub settings: pages::settings::SettingsState,
    pub battery: pages::battery::BatteryState,
    pub system_power: pages::system_power::SystemPowerState,
    pub rgb: pages::rgb::RgbState,
    pub automation: pages::automation::AutomationState,
    pub dashboard: pages::dashboard::DashboardState,
    pub gpu: pages::gpu::GpuState,
    pub battery_limit_slider: Entity<SliderState>,
    pub rgb_brightness_slider: Entity<SliderState>,
    pub rgb_hex_input: Entity<InputState>,
    pub sp_vidpid_input: Entity<InputState>,
    pub sp_freq_slider: Entity<SliderState>,
    pub cpu_unified_slider: Entity<SliderState>,
    pub cpu_stapm_slider: Entity<SliderState>,
    pub cpu_slow_slider: Entity<SliderState>,
    pub cpu_fast_slider: Entity<SliderState>,
    pub usbc_split_slider: Entity<SliderState>,
    pub usbc_buf_slider: Entity<SliderState>,
    pub gpu_uv_slider: Entity<SliderState>,
    pub gpu_max_slider: Entity<SliderState>,
    pub gpu_mem_slider: Entity<SliderState>,
    pub overlays: overlays::OverlayState,
    pub shortcut_recorder_focus: gpui::FocusHandle,
    pub app_picker_search_input: Entity<InputState>,
    pub app_picker_custom_input: Entity<InputState>,
    pub lights_off_start_select: Entity<SelectState<Vec<SharedString>>>,
    pub lights_off_end_select: Entity<SelectState<Vec<SharedString>>>,
    pub gpu_cpu_profile_select: Entity<SelectState<Vec<String>>>,
    pub auto_ac_profile_select: Entity<SelectState<Vec<String>>>,
    pub auto_bat_profile_select: Entity<SelectState<Vec<String>>>,
    pub auto_game_profile_select: Entity<SelectState<Vec<String>>>,
    pub auto_idle_timeout_select: Entity<SelectState<Vec<String>>>,
    pub auto_cal_interval_select: Entity<SelectState<Vec<String>>>,
    pub dark: bool,
    kit_dark: Option<(bool, Option<u32>)>,
    window_appearance: WindowAppearance,
    pub sliders_dirty: bool,
    syncing_sliders: bool,
    pub hydrating: bool,
    pub page_scrolls: [ui::SmoothScroll; 7],
    pub theme_override: Option<bool>,
}

impl CenterApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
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

        let battery_limit_slider = cx.new(|_| {
            SliderState::new()
                .min(40.0)
                .max(100.0)
                .step(1.0)
                .default_value(80.0)
        });
        cx.subscribe(&battery_limit_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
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

        let rgb_brightness_slider = cx.new(|_| {
            SliderState::new()
                .min(5.0)
                .max(100.0)
                .step(1.0)
                .default_value(100.0)
        });
        cx.subscribe(&rgb_brightness_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let extract = |val: SliderValue| -> i32 {
                let raw = match val {
                    SliderValue::Single(v) | SliderValue::Range(_, v) => v,
                };
                (raw.round() as i32).clamp(5, 100)
            };
            match *event {
                SliderEvent::Change(val) => {
                    this.rgb.set_brightness_preview(extract(val));
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.apply_rgb_brightness(extract(val), cx);
                }
            }
        })
        .detach();

        let rgb_hex_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("#ffffff")
        });
        cx.subscribe(&rgb_hex_input, |this, input, event: &InputEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                let raw = input.read(cx).value().to_string();
                if let Some(norm) = pages::rgb::sanitize_hex(&raw) {
                    if norm != pages::rgb::effective_hex(&this.rgb.config) {
                        this.apply_rgb_hex(norm, cx);
                    }
                }
            }
        })
        .detach();

        let sp_vidpid_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("0b95:1790")
        });
        cx.subscribe(&sp_vidpid_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let raw = input.read(cx).value().to_string();
                this.add_system_power_usb_exclude(raw, cx);
            }
        })
        .detach();

        let sp_freq_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1000.0)
                .step(1.0)
                .default_value(1000.0)
        });
        cx.subscribe(&sp_freq_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            match event {
                SliderEvent::Change(SliderValue::Single(v)) => {
                    let khz = this.system_power.freq_from_pct(*v);
                    this.system_power.freq_draft_khz = Some(khz);
                    cx.notify();
                }
                SliderEvent::Release(SliderValue::Single(v)) => {
                    let khz = this.system_power.freq_from_pct(*v);
                    this.system_power.freq_draft_khz = Some(khz);
                    this.apply_system_power_freq(cx);
                }
                _ => {}
            }
        })
        .detach();

        let cpu_unified_slider = cx.new(|_| {
            SliderState::new().min(5.0).max(80.0).step(1.0).default_value(45.0)
        });
        cx.subscribe(&cpu_unified_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let (raw, released) = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v)) => (v.round() as i32, false),
                SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => (v.round() as i32, true),
            };
            this.gpu.set_cpu_value("unified", raw);
            if released {
                this.apply_cpu_bg(cx);
            }
            cx.notify();
        })
        .detach();

        let cpu_stapm_slider = cx.new(|_| {
            SliderState::new().min(5.0).max(80.0).step(1.0).default_value(45.0)
        });
        cx.subscribe(&cpu_stapm_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let (raw, released) = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v)) => (v.round() as i32, false),
                SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => (v.round() as i32, true),
            };
            this.gpu.set_cpu_value("stapm", raw);
            if released {
                this.apply_cpu_bg(cx);
            }
            cx.notify();
        })
        .detach();

        let cpu_slow_slider = cx.new(|_| {
            SliderState::new().min(5.0).max(80.0).step(1.0).default_value(45.0)
        });
        cx.subscribe(&cpu_slow_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let (raw, released) = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v)) => (v.round() as i32, false),
                SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => (v.round() as i32, true),
            };
            this.gpu.set_cpu_value("slow", raw);
            if released {
                this.apply_cpu_bg(cx);
            }
            cx.notify();
        })
        .detach();

        let cpu_fast_slider = cx.new(|_| {
            SliderState::new().min(5.0).max(80.0).step(1.0).default_value(45.0)
        });
        cx.subscribe(&cpu_fast_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let (raw, released) = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v)) => (v.round() as i32, false),
                SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => (v.round() as i32, true),
            };
            this.gpu.set_cpu_value("fast", raw);
            if released {
                this.apply_cpu_bg(cx);
            }
            cx.notify();
        })
        .detach();

        let usbc_split_slider = cx.new(|_| {
            SliderState::new().min(0.0).max(100.0).step(1.0).default_value(0.0)
        });
        cx.subscribe(&usbc_split_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let extract = |val: SliderValue| -> f32 {
                match val {
                    SliderValue::Single(v) | SliderValue::Range(_, v) => v,
                }
            };
            match *event {
                SliderEvent::Change(val) => {
                    let watts = this.gpu.usbc_slider_pct_to_watts(extract(val));
                    this.gpu.set_usbc_split_preview(watts);
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    let watts = this.gpu.usbc_slider_pct_to_watts(extract(val));
                    this.gpu.set_usbc_split_preview(watts);
                    this.apply_usbc_sliders_bg(cx);
                }
            }
        })
        .detach();

        let usbc_buf_slider = cx.new(|_| {
            SliderState::new().min(15.0).max(25.0).step(1.0).default_value(25.0)
        });
        cx.subscribe(&usbc_buf_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let extract = |val: SliderValue| -> i32 {
                match val {
                    SliderValue::Single(v) | SliderValue::Range(_, v) => v.round() as i32,
                }
            };
            match *event {
                SliderEvent::Change(val) => {
                    this.gpu.set_usbc_buf_preview(extract(val));
                    this.sliders_dirty = true;
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.gpu.set_usbc_buf_preview(extract(val));
                    this.sliders_dirty = true;
                    this.apply_usbc_sliders_bg(cx);
                }
            }
        })
        .detach();

        let gpu_uv_slider = cx.new(|_| {
            SliderState::new().min(0.0).max(255.0).step(5.0).default_value(0.0)
        });
        cx.subscribe(&gpu_uv_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let raw = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v))
                | SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => v.round() as i32,
            };
            this.gpu.set_uv(raw);
            cx.notify();
        })
        .detach();

        let gpu_max_slider = cx.new(|_| {
            SliderState::new().min(1200.0).max(3000.0).step(25.0).default_value(3000.0)
        });
        cx.subscribe(&gpu_max_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let raw = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v))
                | SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => v.round() as i32,
            };
            this.gpu.set_max_cap(raw);
            cx.notify();
        })
        .detach();

        let gpu_mem_slider = cx.new(|_| {
            SliderState::new().min(-1000.0).max(2000.0).step(25.0).default_value(0.0)
        });
        cx.subscribe(&gpu_mem_slider, |this, _slider, event: &SliderEvent, cx| {
            if this.syncing_sliders {
                return;
            }
            let raw = match *event {
                SliderEvent::Change(SliderValue::Single(v))
                | SliderEvent::Change(SliderValue::Range(_, v))
                | SliderEvent::Release(SliderValue::Single(v))
                | SliderEvent::Release(SliderValue::Range(_, v)) => v.round() as i32,
            };
            this.gpu.set_mem(raw);
            cx.notify();
        })
        .detach();

        let app_picker_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter installed apps or Steam games…")
        });
        cx.subscribe(&app_picker_search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.overlays.app_picker.filter = input.read(cx).value().to_string();
                cx.notify();
            }
        })
        .detach();

        let app_picker_custom_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Custom process name (e.g. blender)")
        });
        cx.subscribe(&app_picker_custom_input, |this, input, event: &InputEvent, cx| {
            match event {
                InputEvent::Change => {
                    this.overlays.app_picker.custom_process = input.read(cx).value().to_string();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let proc = input.read(cx).value().trim().to_string();
                    if !proc.is_empty() {
                        this.automation_add_game_bg(proc, cx);
                        this.overlays.app_picker.custom_process.clear();
                        cx.notify();
                    }
                }
                _ => {}
            }
        })
        .detach();

        let time_slots: Vec<SharedString> = (0..48)
            .map(|i| SharedString::from(format!("{:02}:{:02}", i / 2, (i % 2) * 30)))
            .collect();
        let lights_off_start_select = cx.new(|cx| {
            SelectState::new(time_slots.clone(), None, window, cx)
        });
        cx.subscribe(
            &lights_off_start_select,
            |this, _sel, event: &SelectEvent<Vec<SharedString>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_set_lights_time("lights_off_start", val.to_string(), cx);
                }
            },
        )
        .detach();

        let lights_off_end_select = cx.new(|cx| {
            SelectState::new(time_slots, None, window, cx)
        });
        cx.subscribe(
            &lights_off_end_select,
            |this, _sel, event: &SelectEvent<Vec<SharedString>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_set_lights_time("lights_off_end", val.to_string(), cx);
                }
            },
        )
        .detach();

        let default_profiles: Vec<String> = vec![
            "Quiet".into(),
            "Balanced".into(),
            "Performance".into(),
            "Gaming".into(),
        ];
        let gpu_cpu_profile_select = cx.new(|cx| {
            SelectState::new(default_profiles.clone(), None, window, cx)
        });
        cx.subscribe(
            &gpu_cpu_profile_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    if let Some(idx) = this.gpu.cpu_profiles.iter().position(|(_, n)| n == val) {
                        this.gpu.select_cpu_profile(idx);
                        this.sliders_dirty = true;
                        cx.notify();
                    }
                }
            },
        )
        .detach();

        let auto_ac_profile_select = cx.new(|cx| {
            SelectState::new(default_profiles.clone(), None, window, cx)
        });
        cx.subscribe(
            &auto_ac_profile_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_select_ac_profile(val, cx);
                }
            },
        )
        .detach();

        let auto_bat_profile_select = cx.new(|cx| {
            SelectState::new(default_profiles, None, window, cx)
        });
        cx.subscribe(
            &auto_bat_profile_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_select_bat_profile(val, cx);
                }
            },
        )
        .detach();

        let auto_game_profile_select = cx.new(|cx| {
            SelectState::new(vec!["Performance".into(), "Gaming".into()], None, window, cx)
        });
        cx.subscribe(
            &auto_game_profile_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_select_game_profile(val, cx);
                }
            },
        )
        .detach();

        let auto_idle_timeout_select = cx.new(|cx| {
            SelectState::new(
                pages::automation::AutomationState::idle_timeout_options(),
                None,
                window,
                cx,
            )
        });
        cx.subscribe(
            &auto_idle_timeout_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    this.automation_select_idle_timeout(val, cx);
                }
            },
        )
        .detach();

        let auto_cal_interval_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    "14 days".to_string(),
                    "30 days".to_string(),
                    "60 days".to_string(),
                ],
                None,
                window,
                cx,
            )
        });
        cx.subscribe(
            &auto_cal_interval_select,
            |this, _sel, event: &SelectEvent<Vec<String>>, cx| {
                if this.syncing_sliders {
                    return;
                }
                if let SelectEvent::Confirm(Some(val)) = event {
                    let days: i64 = match val.as_str() {
                        "14 days" => 14,
                        "60 days" => 60,
                        _ => 30,
                    };
                    this.automation.cal_interval = days;
                    cx.notify();
                    Self::automation_patch_bg(
                        cx,
                        vec![(
                            "charge_calibration_interval_days".to_string(),
                            gigamate_common::json::JsonValue::Int(days),
                        )],
                    );
                }
            },
        )
        .detach();

        let app = Self {
            selected: 0,
            pending_section: None,
            highlight_section: None,
            core_status: "core: connecting...".into(),
            settings: pages::settings::SettingsState::blank(),
            battery: pages::battery::BatteryState::empty(),
            system_power: pages::system_power::SystemPowerState::empty(),
            rgb: pages::rgb::RgbState::offline(),
            automation: pages::automation::AutomationState::blank(),
            dashboard: pages::dashboard::DashboardState::blank(),
            gpu: pages::gpu::GpuState::blank(),
            battery_limit_slider,
            rgb_brightness_slider,
            rgb_hex_input,
            sp_vidpid_input,
            sp_freq_slider,
            cpu_unified_slider,
            cpu_stapm_slider,
            cpu_slow_slider,
            cpu_fast_slider,
            usbc_split_slider,
            usbc_buf_slider,
            gpu_uv_slider,
            gpu_max_slider,
            gpu_mem_slider,
            overlays: overlays::OverlayState::default(),
            shortcut_recorder_focus: cx.focus_handle(),
            app_picker_search_input,
            app_picker_custom_input,
            lights_off_start_select,
            lights_off_end_select,
            gpu_cpu_profile_select,
            auto_ac_profile_select,
            auto_bat_profile_select,
            auto_game_profile_select,
            auto_idle_timeout_select,
            auto_cal_interval_select,
            dark,
            kit_dark,
            window_appearance: appearance,
            sliders_dirty: false,
            syncing_sliders: false,
            hydrating: true,
            page_scrolls: std::array::from_fn(|_| ui::SmoothScroll::new()),
            theme_override: None,
        };

        Self::hydrate_startup(cx);
        Self::start_polling(cx);
        app
    }

    /// Synchronize GPU/CPU slider entities with `self.gpu` state.
    pub fn sync_gpu_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prev = self.syncing_sliders;
        self.syncing_sliders = true;
        let g = &self.gpu;
        let (u, st, sl, fa) = (
            g.cpu_unified as f32,
            g.cpu_stapm as f32,
            g.cpu_slow as f32,
            g.cpu_fast as f32,
        );
        let (us, ub) = (g.usbc_split_to_slider_pct(), g.usbc_buf as f32);
        let (uv, mx, mm) = (g.uv as f32, g.max_cap as f32, g.mem as f32);
        self.cpu_unified_slider.update(cx, |s, cx| s.set_value(u, window, cx));
        self.cpu_stapm_slider.update(cx, |s, cx| s.set_value(st, window, cx));
        self.cpu_slow_slider.update(cx, |s, cx| s.set_value(sl, window, cx));
        self.cpu_fast_slider.update(cx, |s, cx| s.set_value(fa, window, cx));
        self.usbc_split_slider.update(cx, |s, cx| s.set_value(us, window, cx));
        self.usbc_buf_slider.update(cx, |s, cx| s.set_value(ub, window, cx));
        self.gpu_uv_slider.update(cx, |s, cx| s.set_value(uv, window, cx));
        self.gpu_max_slider.update(cx, |s, cx| s.set_value(mx, window, cx));
        self.gpu_mem_slider.update(cx, |s, cx| s.set_value(mm, window, cx));
        self.syncing_sliders = prev;
    }

    /// Synchronize all slider/input entities across Battery, RGB, and CPU & GPU
    /// pages with their loaded state. Called only when `sliders_dirty` is set.
    fn sync_all_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.syncing_sliders = true;
        let bat_val = self.battery.slider_val.clamp(40, 100) as f32;
        self.battery_limit_slider
            .update(cx, |s, cx| s.set_value(bat_val, window, cx));
        let rgb_pct = pages::rgb::effective_pct(&self.rgb.config).clamp(5, 100) as f32;
        self.rgb_brightness_slider
            .update(cx, |s, cx| s.set_value(rgb_pct, window, cx));
        let rgb_hex = pages::rgb::effective_hex(&self.rgb.config);
        self.rgb_hex_input
            .update(cx, |inp, cx| inp.set_value(rgb_hex, window, cx));
        let freq_val = self.system_power.freq_slider_pct();
        self.sp_freq_slider
            .update(cx, |s, cx| s.set_value(freq_val, window, cx));
        let (sh, sm) = self.automation.lights_time("lights_off_start", "23:00");
        let start_slot = SharedString::from(format!("{sh:02}:{:02}", if sm < 30 { 0 } else { 30 }));
        self.lights_off_start_select
            .update(cx, |sel, cx| sel.set_selected_value(&start_slot, window, cx));
        let (eh, em) = self.automation.lights_time("lights_off_end", "07:00");
        let end_slot = SharedString::from(format!("{eh:02}:{:02}", if em < 30 { 0 } else { 30 }));
        self.lights_off_end_select
            .update(cx, |sel, cx| sel.set_selected_value(&end_slot, window, cx));

        let cpu_prof_items = self.gpu.cpu_profile_names();
        let cpu_prof_val = self.gpu.cpu_profile_name();
        self.gpu_cpu_profile_select.update(cx, |sel, cx| {
            sel.set_items(cpu_prof_items, window, cx);
            sel.set_selected_value(&cpu_prof_val, window, cx);
        });

        let ac_items: Vec<String> = self
            .automation
            .ac_profile_options()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        let ac_val = self.automation.ac_profile_name();
        self.auto_ac_profile_select.update(cx, |sel, cx| {
            sel.set_items(ac_items, window, cx);
            sel.set_selected_value(&ac_val, window, cx);
        });

        let bat_items: Vec<String> = self
            .automation
            .bat_profile_options()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        let bat_val = self.automation.bat_profile_name();
        self.auto_bat_profile_select.update(cx, |sel, cx| {
            sel.set_items(bat_items, window, cx);
            sel.set_selected_value(&bat_val, window, cx);
        });

        let game_items: Vec<String> = self
            .automation
            .game_profile_options()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        let game_val = self.automation.game_profile_name();
        self.auto_game_profile_select.update(cx, |sel, cx| {
            sel.set_items(game_items, window, cx);
            sel.set_selected_value(&game_val, window, cx);
        });

        let idle_val = self.automation.current_idle_label();
        self.auto_idle_timeout_select
            .update(cx, |sel, cx| sel.set_selected_value(&idle_val, window, cx));

        let cal_val = match self.automation.cal_interval {
            14 => "14 days".to_string(),
            60 => "60 days".to_string(),
            _ => "30 days".to_string(),
        };
        self.auto_cal_interval_select
            .update(cx, |sel, cx| sel.set_selected_value(&cal_val, window, cx));

        self.sync_gpu_sliders(window, cx);
        self.syncing_sliders = false;
    }

    fn active_ui_accent(&self) -> Option<u32> {
        let ui_cfg = if self.settings.config.get("ui_accent_follow_profile").is_some()
            || self.settings.config.get("ui_accent_color").is_some()
        {
            &self.settings.config
        } else {
            &self.dashboard.config
        };
        let profile_cfg = if self.automation.config.get("profile_rgb_map").is_some() {
            &self.automation.config
        } else {
            &self.dashboard.config
        };
        theme::resolve_ui_accent(ui_cfg, profile_cfg, self.dashboard.active)
    }

    /// Resolve effective dark/light mode from user preference + desktop
    /// appearance and synchronize `gpui_component::Theme` if it changed.
    pub fn sync_theme(&mut self, cx: &mut Context<Self>) {
        let want_dark = self.theme_override.unwrap_or_else(|| {
            match self.settings.theme_pref().as_str() {
                "light" => false,
                "dark" => true,
                _ => !matches!(
                    self.window_appearance,
                    WindowAppearance::Light | WindowAppearance::VibrantLight
                ),
            }
        });
        self.dark = want_dark;
        let accent = self.active_ui_accent();
        theme::sync_gpui_component_theme(want_dark, accent, &mut self.kit_dark, cx);
    }

    /// Active Aero Instrument design tokens, tinted by the active profile.
    pub fn tokens(&self) -> ThemeTokens {
        ThemeTokens::for_mode(self.dark).with_accent_color(self.active_ui_accent())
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
            1 => {
                self.system_power.refresh();
                self.gpu.refresh(false);
                self.gpu.set_cpu_pid(self.system_power.editing_id());
                self.sliders_dirty = true;
            }
            2 => {
                self.gpu.refresh(false);
                self.sliders_dirty = true;
            }
            3 => {
                self.battery.refresh();
                self.sliders_dirty = true;
            }
            _ => {}
        }
        self.sync_theme(cx);
        cx.notify();
    }

    /// Returns true if `section` is currently glowing from a deep-link jump.
    pub fn is_section_highlighted(&self, section: &str) -> bool {
        self.highlight_section
            .as_ref()
            .is_some_and(|(s, _)| s == section)
    }

    /// Deep-link navigation supporting `"page"` or `"page:section"` targets.
    pub fn navigate_to(&mut self, target: &str, cx: &mut Context<Self>) {
        let (page, section) = match target.split_once(':') {
            Some((p, s)) => (p.trim(), Some(s.trim().to_string())),
            None => (target.trim(), None),
        };
        let sec = section.filter(|s| !s.is_empty());
        self.pending_section = sec.clone();
        if let Some(sec_name) = sec {
            let started = Instant::now();
            self.highlight_section = Some((sec_name, started));
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(4000))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this
                        .highlight_section
                        .as_ref()
                        .is_some_and(|(_, ts)| *ts == started)
                    {
                        this.highlight_section = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.highlight_section = None;
        }
        let idx = match page.to_ascii_lowercase().as_str() {
            "overview" | "dashboard" => 0,
            "system_power" | "system-power" | "power" => 1,
            "gpu" | "cpu_gpu" | "cpu-gpu" | "cpu & gpu" => 2,
            "battery" => 3,
            "keyboard" | "rgb" => 4,
            "automation" | "profiles" => 5,
            "settings" => 6,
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
                    let system_power = pages::system_power::SystemPowerState::load();
                    let gpu = pages::gpu::GpuState::load();
                    let battery = pages::battery::BatteryState::load();
                    let rgb = pages::rgb::RgbState::load();
                    let automation = pages::automation::AutomationState::load();
                    (
                        core_status,
                        settings,
                        dashboard,
                        system_power,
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
                this.system_power = loaded.3;
                this.gpu = loaded.4;
                this.gpu.set_cpu_pid(this.system_power.editing_id());
                this.battery = loaded.5;
                this.rgb = loaded.6;
                this.automation = loaded.7;
                this.hydrating = false;
                this.sliders_dirty = true;
                this.sync_theme(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Adaptive live telemetry poller: polls at 250 ms while a dGPU transition
    /// or gate confirmation is active, and 1.5 s otherwise.
    fn start_polling(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut fast = false;
            let mut caps_loaded = false;
            let mut limits_loaded = false;
            let mut last_power_key: Option<(Option<bool>, Option<i64>)> = None;
            let mut last_cfg: Option<gigamate_common::json::JsonValue> = None;
            loop {
                let sleep_ms = if fast { 250 } else { 1500 };
                cx.background_executor()
                    .timer(Duration::from_millis(sleep_ms))
                    .await;
                let Ok(is_overview) = this.read_with(cx, |this, _| this.selected == 0) else {
                    break;
                };
                let is_system_power = this
                    .read_with(cx, |this, _| this.selected == 1)
                    .unwrap_or(false);
                let fetch_caps = !caps_loaded;
                let prev_limits_loaded = limits_loaded;
                let prev_power_key = last_power_key;
                let (snap, caps, limits, cur_power_key, sys_power) = cx
                    .background_executor()
                    .spawn(async move {
                        let s = ipc::rpc(
                            "snapshot",
                            Duration::from_secs(5),
                            &[(
                                "overview",
                                gigamate_common::json::JsonValue::Bool(is_overview),
                            )],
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
                        let cur_power_key = s
                            .as_ref()
                            .map(|snap| (snap.get_bool("ac_online"), snap.get_i64("acpi_profile")));
                        let power_changed =
                            cur_power_key.is_some() && cur_power_key != prev_power_key;
                        let l = if is_overview && (!prev_limits_loaded || power_changed) {
                            ipc::rpc("power_limits.get", Duration::from_secs(5), &[]).ok()
                        } else {
                            None
                        };
                        let sp = if is_system_power {
                            ipc::system_power_status().ok()
                        } else {
                            None
                        };
                        (s, c, l, cur_power_key, sp)
                    })
                    .await;
                if caps.is_some() {
                    caps_loaded = true;
                }
                if limits.is_some() {
                    limits_loaded = true;
                    if cur_power_key.is_some() {
                        last_power_key = cur_power_key;
                    }
                }
                let changed = snap.is_some()
                    || caps.is_some()
                    || limits.is_some()
                    || sys_power.is_some();
                let alive = this
                    .update(cx, |this, cx| {
                        if changed {
                            this.dashboard.apply_snapshot(
                                snap.as_ref(),
                                caps.as_ref(),
                                limits.as_ref(),
                            );
                        }
                        if let Some(ref sp) = sys_power {
                            this.system_power.apply_status(sp);
                        }
                        if let Some(ref s) = snap {
                            this.overlays.transition.apply_snapshot(s);
                            this.overlays.gate_confirm.apply_snapshot(s);
                            if this.gpu.apply_snapshot(s) {
                                this.sliders_dirty = true;
                            }
                            let editing_id = this.system_power.editing_id();
                            if !this.gpu.cpu_dirty && this.gpu.cpu_pid != editing_id {
                                this.gpu.set_cpu_pid(editing_id);
                                this.sliders_dirty = true;
                            }
                            if this.battery.apply_snapshot(s) {
                                this.sliders_dirty = true;
                            }
                            if this.rgb.apply_snapshot(s) {
                                this.sliders_dirty = true;
                            }
                            if let Some(cfg) = s.get("config") {
                                if last_cfg.as_ref() != Some(cfg) {
                                    this.automation.apply_config(cfg);
                                    this.settings.apply_config(cfg);
                                    this.sliders_dirty = true;
                                    last_cfg = Some(cfg.clone());
                                }
                            }
                        }
                        fast = this.overlays.transition.active
                            || this.overlays.gate_confirm.open
                            || this.gpu.transitioning
                            || this.gpu.gate_busy;
                        if changed {
                            // Keep kit theme in sync if settings changed theme_pref.
                            this.sync_theme(cx);
                            cx.notify();
                        }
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
        let ctrl_hover = t.surface_container_highest;
        let ctrl_fg = t.text_secondary;

        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(t.text_primary))
                    .child("GigaMate"),
            );
        if let Some(name) = model {
            left = left.child(ui::status_pill(name, Tone::Neutral, t));
        }

        let win_btn = |id: &'static str, glyph: &'static str, area: WindowControlArea| {
            div()
                .id(id)
                .window_control_area(area)
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .items_center()
                .justify_center()
                .w(px(30.0))
                .h(px(26.0))
                .rounded(px(6.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(ctrl_fg))
                .cursor_pointer()
                .child(glyph)
        };

        let controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .ml(px(6.0))
            .child(
                win_btn("win-min", "—", WindowControlArea::Min)
                    .hover(move |s| s.bg(rgb(ctrl_hover)))
                    .on_click(|_e: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        window.minimize_window();
                    }),
            )
            .child(
                win_btn("win-max", "□", WindowControlArea::Max)
                    .hover(move |s| s.bg(rgb(ctrl_hover)))
                    .on_click(|_e: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        window.zoom_window();
                    }),
            )
            .child(
                win_btn("win-close", "×", WindowControlArea::Close)
                    .hover(|s| s.bg(rgb(0xEF4444)).text_color(rgb(0xFFFFFF)))
                    .on_click(|_e: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        window.remove_window();
                        cx.quit();
                    }),
            );

        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(ui::status_pill(version_pill, Tone::Neutral, t))
            .child(controls);

        div()
            .id("top-instrument-bar")
            .window_control_area(WindowControlArea::Drag)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(38.0))
            .pl(px(16.0))
            .pr(px(8.0))
            .bg(rgb(t.surface_container_low))
            .border_b_1()
            .border_color(rgb(t.outline_variant))
            .on_mouse_down(gpui::MouseButton::Left, |ev, window, _cx| {
                if ev.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .child(left)
            .child(right)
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
                    .w(px(42.0))
                    .h(px(42.0))
                    .mb(px(8.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                        this.select_page(0, cx);
                    }))
                    .child(gpui::img("gigamate.svg").w(px(42.0)).h(px(42.0))),
            )
            // 7 vertical icon+label nav buttons (58px height).
            .children(NAV_ITEMS.iter().enumerate().map(|(i, (key, label, icon_path))| {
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
                    .child({
                        // Amber dot on System Power while conflicts are live.
                        let show_dot = *key == "system_power"
                            && self.system_power.conflict_count > 0;
                        div()
                            .relative()
                            .child(ui::icon(icon_path, 20.0, icon_color))
                            .when(show_dot, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top(px(-2.0))
                                        .right(px(-3.0))
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .rounded_full()
                                        .bg(rgb(t.warning.fg))
                                        .border_1()
                                        .border_color(rgb(t.surface_container_low)),
                                )
                            })
                    })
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
            // Bottom Daemon ON/OFF/Loading compact rounded footer pill.
            .child({
                let (pill_bg, pill_border, pill_fg, pill_label) = if self.hydrating {
                    (
                        t.surface_container_high,
                        t.outline_variant,
                        t.text_muted,
                        "…",
                    )
                } else if daemon_ok {
                    (t.success.container, t.success.border, t.success.fg, "ON")
                } else {
                    (t.error.container, t.error.border, t.error.fg, "OFF")
                };
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(5.0))
                    .px(px(12.0))
                    .py(px(4.0))
                    .rounded(px(999.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(pill_border))
                    .child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .rounded_full()
                            .bg(rgb(pill_fg)),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(pill_fg))
                            .child(pill_label),
                    )
            })
    }

    fn render_page(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.selected {
            0 => self.render_dashboard(window, cx).into_any_element(),
            1 => self.render_system_power(window, cx).into_any_element(),
            2 => self.render_gpu(window, cx).into_any_element(),
            3 => self.render_battery(window, cx).into_any_element(),
            4 => self.render_rgb(window, cx).into_any_element(),
            5 => self.render_automation(window, cx).into_any_element(),
            6 => self.render_settings(window, cx).into_any_element(),
            _ => self.render_dashboard(window, cx).into_any_element(),
        };
        let t = self.tokens();
        let top_tint: gpui::Hsla = rgb(t.primary).into();
        let base_bg: gpui::Hsla = rgb(t.surface).into();
        let ambient_top = gpui::Hsla {
            a: if t.dark { 0.09 } else { 0.07 },
            ..top_tint
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .bg(gpui::linear_gradient(
                180.0,
                gpui::linear_color_stop(ambient_top, 0.0),
                gpui::linear_color_stop(base_bg, 0.70),
            ))
            .child(content)
    }
}

impl Render for CenterApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.sliders_dirty {
            self.sliders_dirty = false;
            self.sync_all_sliders(window, cx);
        }
        let t = self.tokens();
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(theme::UI_FONT)
            .bg(rgb(t.surface))
            .text_color(rgb(t.text_primary))
            .child(self.render_top_bar(&t))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.0))
                    .child(self.render_sidebar(&t, cx))
                    .child(self.render_page(window, cx)),
            )
            .children(self.render_overlays(&t, cx))
    }
}

fn spawn_window_activator(
    mut rx: Receiver<()>,
    window_handle: gpui::WindowHandle<gpui_component::Root>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        loop {
            let (received, next_rx) = cx
                .background_executor()
                .spawn(async move {
                    if rx.recv().is_err() {
                        return (false, rx);
                    }
                    while rx.try_recv().is_ok() {}
                    (true, rx)
                })
                .await;
            rx = next_rx;
            if !received {
                break;
            }
            let _ = window_handle.update(cx, |_, window, _| {
                window.activate_window();
            });
        }
    })
    .detach();
}

#[derive(Default)]
struct GateConfirmArgs {
    enabled: bool,
    trigger: Option<String>,
    target_mode: Option<String>,
    prev_mode: Option<String>,
    page: Option<String>,
    theme: Option<bool>,
}

fn parse_gate_confirm_args() -> GateConfirmArgs {
    let mut out = GateConfirmArgs::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--gate-confirm" {
            out.enabled = true;
        } else if arg == "--trigger" {
            out.trigger = args.next();
        } else if let Some(val) = arg.strip_prefix("--trigger=") {
            out.trigger = Some(val.to_string());
        } else if arg == "--target-mode" {
            out.target_mode = args.next();
        } else if let Some(val) = arg.strip_prefix("--target-mode=") {
            out.target_mode = Some(val.to_string());
        } else if arg == "--prev-mode" {
            out.prev_mode = args.next();
        } else if let Some(val) = arg.strip_prefix("--prev-mode=") {
            out.prev_mode = Some(val.to_string());
        } else if arg == "--page" {
            out.page = args.next();
        } else if let Some(val) = arg.strip_prefix("--page=") {
            out.page = Some(val.to_string());
        } else if arg == "--theme" {
            out.theme = args.next().and_then(|v| match v.as_str() {
                "dark" => Some(true),
                "light" => Some(false),
                _ => None,
            });
        } else if let Some(val) = arg.strip_prefix("--theme=") {
            out.theme = match val {
                "dark" => Some(true),
                "light" => Some(false),
                _ => None,
            };
        }
    }
    out
}

fn main() {
    for arg in std::env::args().skip(1) {
        if arg == "--version" || arg == "-V" {
            println!("gigamate-center {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        if arg == "--help" || arg == "-h" {
            println!(
                "gigamate-center {}\n\nUsage: gigamate-center [OPTIONS]\n\nOptions:\n  --page <TAB>               Open initial tab (overview, gpu, keyboard, automation, battery, settings)\n  --theme <MODE>             Override theme for this session (dark, light)\n  --gate-confirm             Open dGPU power-gate confirmation dialog\n  --trigger <NAME>           Gate trigger source\n  --target-mode <MODE>       Target power mode\n  --prev-mode <MODE>         Previous power mode\n  -h, --help                 Print help\n  -V, --version              Print version",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
    }

    let gate_args = parse_gate_confirm_args();
    if gate_args.enabled {
        overlays::run_gate_confirm_window(
            gate_args.trigger,
            gate_args.target_mode,
            gate_args.prev_mode,
        );
        return;
    }

    let initial_page = gate_args.page;
    let theme_override = gate_args.theme;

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
                        window_decorations: Some(WindowDecorations::Client),
                        titlebar: None,
                        app_id: Some("gigamate-center".into()),
                        window_min_size: Some(size(px(920.0), px(640.0))),
                        // Keep full native refresh rate when focused even on
                        // power-saver / battery (gpui-pre's default 33.3ms cap
                        // interacts with Wayland's 16.7ms retry timer to drop
                        // scrolling to ~22.5 FPS).
                        low_power_frame_interval: None,
                        thermal_frame_interval: None,
                        ..Default::default()
                    },
                    |window, cx| {
                        window.set_window_title("GigaMate Center");
                        let center_app = cx.new(|cx| {
                            let mut app = CenterApp::new(window, cx);
                            app.theme_override = theme_override;
                            if theme_override.is_some() {
                                app.sync_theme(cx);
                            }
                            if let Some(ref page) = initial_page {
                                app.navigate_to(page, cx);
                            }
                            app
                        });
                        cx.new(|cx| gpui_component::Root::new(center_app, window, cx))
                    },
                )
                .unwrap();

            if let Some(rx) = activate_rx {
                spawn_window_activator(rx, window_handle, cx);
            }
            // Keep the single-instance guard alive for the process lifetime
            // (the `run` setup closure returns once the event loop starts).
            std::mem::forget(instance);
        });
}
