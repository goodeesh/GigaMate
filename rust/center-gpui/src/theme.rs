//! Aero Instrument design tokens (Dark & Light) for GigaMate Center GPUI,
//! matching `src/gigamate/ui/theme.py`.

use gpui::App;

use gigamate_common::json::JsonValue;

/// Primary UI sans-serif font family.
pub const UI_FONT: &str = "Inter";

/// Monospace font family for numeric readouts, tables, watts, temps, RPM, and hex codes.
pub const MONO_FONT: &str = "JetBrains Mono";

/// Semantic foreground / container / border triplet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToneColors {
    pub fg: u32,
    pub container: u32,
    pub border: u32,
}

/// Semantic tone selector for pills, banners, and badges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Success,
    Gated,
    Warning,
    Error,
    Info,
    Neutral,
}

/// Dynamic profile accent colors (Quiet, Balanced, Performance, Gaming).
pub const PROFILE_ACCENTS: [(i64, u32); 4] = [
    (0, 0x3B82F6), // Quiet — cobalt blue
    (1, 0x14B8A6), // Balanced — teal
    (2, 0xF59E0B), // Performance — amber
    (3, 0xEF4444), // Gaming — crimson
];

/// Immutable Aero Instrument design tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeTokens {
    pub dark: bool,

    // Surfaces
    pub surface: u32,
    pub surface_container_low: u32,
    pub surface_container: u32,
    pub surface_container_high: u32,
    pub surface_container_highest: u32,
    pub surface_disabled: u32,

    // Text & Outlines
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub text_disabled: u32,
    pub outline: u32,
    pub outline_variant: u32,
    pub divider: u32,

    // Brand & Accent
    pub primary: u32,
    pub on_primary: u32,
    pub primary_container: u32,
    pub on_primary_container: u32,
    pub primary_hover: u32,
    pub accent_cta: u32,
    pub accent_cta_hover: u32,
    pub accent_cta_pressed: u32,
    pub on_accent_cta: u32,

    // Semantic tones
    pub success: ToneColors,
    pub gated: ToneColors,
    pub warning: ToneColors,
    pub error: ToneColors,
    pub info: ToneColors,
    pub danger_cta: u32,
    pub danger_cta_hover: u32,
}

impl ThemeTokens {
    pub const fn dark() -> Self {
        Self {
            dark: true,

            surface: 0x0A0A0C,
            surface_container_low: 0x0F0F13,
            surface_container: 0x131317,
            surface_container_high: 0x1A1A20,
            surface_container_highest: 0x23232B,
            surface_disabled: 0x101014,

            text_primary: 0xFAFAFA,
            text_secondary: 0xA1A1AA,
            text_muted: 0x71717A,
            text_disabled: 0x52525B,
            outline: 0x3F3F4A,
            outline_variant: 0x27272F,
            divider: 0x27272F,

            primary: 0x14B8A6,
            on_primary: 0x042F2E,
            primary_container: 0x112A2A,
            on_primary_container: 0x5EEAD4,
            primary_hover: 0x163838,
            accent_cta: 0x14B8A6,
            accent_cta_hover: 0x2DD4BF,
            accent_cta_pressed: 0x0D9488,
            on_accent_cta: 0x042F2E,

            success: ToneColors {
                fg: 0x10B981,
                container: 0x0E261E,
                border: 0x1F4D3D,
            },
            gated: ToneColors {
                fg: 0x2DD4BF,
                container: 0x0E2626,
                border: 0x1F4D4A,
            },
            warning: ToneColors {
                fg: 0xF59E0B,
                container: 0x2A1F0C,
                border: 0x523C14,
            },
            error: ToneColors {
                fg: 0xEF4444,
                container: 0x2E1315,
                border: 0x5C2326,
            },
            info: ToneColors {
                fg: 0x38BDF8,
                container: 0x0F2233,
                border: 0x1F4260,
            },
            danger_cta: 0xDC2626,
            danger_cta_hover: 0xEF4444,
        }
    }

    pub const fn light() -> Self {
        Self {
            dark: false,

            surface: 0xF4F5F7,
            surface_container_low: 0xECEEF2,
            surface_container: 0xFFFFFF,
            surface_container_high: 0xEEF1F5,
            surface_container_highest: 0xE2E6EC,
            surface_disabled: 0xF1F3F5,

            text_primary: 0x0F172A,
            text_secondary: 0x475569,
            text_muted: 0x64748B,
            text_disabled: 0x94A3B8,
            outline: 0xCBD5E1,
            outline_variant: 0xE2E8F0,
            divider: 0xE2E8F0,

            primary: 0x0D9488,
            on_primary: 0xFFFFFF,
            primary_container: 0xCCFBF1,
            on_primary_container: 0x115E59,
            primary_hover: 0x99F6E4,
            accent_cta: 0x0D9488,
            accent_cta_hover: 0x0F766E,
            accent_cta_pressed: 0x115E59,
            on_accent_cta: 0xFFFFFF,

            success: ToneColors {
                fg: 0x059669,
                container: 0xECFDF5,
                border: 0xA7F3D0,
            },
            gated: ToneColors {
                fg: 0x0D9488,
                container: 0xF0FDFA,
                border: 0x99F6E4,
            },
            warning: ToneColors {
                fg: 0xD97706,
                container: 0xFFFBEB,
                border: 0xFDE68A,
            },
            error: ToneColors {
                fg: 0xDC2626,
                container: 0xFEF2F2,
                border: 0xFECACA,
            },
            info: ToneColors {
                fg: 0x0284C7,
                container: 0xF0F9FF,
                border: 0xBAE6FD,
            },
            danger_cta: 0xDC2626,
            danger_cta_hover: 0xB91C1C,
        }
    }

    pub const fn for_mode(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// Tint surfaces/outlines and derive accent/container/hover tones from an
    /// explicit accent color.
    pub fn with_accent_color(mut self, accent: Option<u32>) -> Self {
        let Some(raw) = accent else {
            return self;
        };
        let luma = relative_luma(raw);
        if self.dark {
            self.surface = blend(self.surface, raw, 0.03);
            self.surface_container_low = blend(self.surface_container_low, raw, 0.05);
            self.surface_container = blend(self.surface_container, raw, 0.06);
            self.surface_container_high = blend(self.surface_container_high, raw, 0.08);
            self.surface_container_highest = blend(self.surface_container_highest, raw, 0.10);
            self.surface_disabled = blend(self.surface_disabled, raw, 0.03);
            self.outline = blend(self.outline, raw, 0.14);
            self.outline_variant = blend(self.outline_variant, raw, 0.12);
            self.divider = blend(self.divider, raw, 0.12);

            let eff = if luma < 0.15 {
                blend(raw, 0xFFFFFF, 0.35)
            } else {
                raw
            };
            self.primary = eff;
            self.accent_cta = eff;
            self.accent_cta_hover = blend(eff, 0xFFFFFF, 0.16);
            self.accent_cta_pressed = blend(eff, 0x000000, 0.18);
            self.primary_container = blend(self.surface_container, eff, 0.20);
            self.primary_hover = blend(self.surface_container, eff, 0.30);
            self.on_primary_container = blend(eff, 0xFFFFFF, 0.38);
            let on_cta = if relative_luma(eff) > 0.52 {
                0x0A0A0C
            } else {
                0xFFFFFF
            };
            self.on_primary = on_cta;
            self.on_accent_cta = on_cta;
        } else {
            self.surface = blend(self.surface, raw, 0.04);
            self.surface_container_low = blend(self.surface_container_low, raw, 0.06);
            self.surface_container = blend(self.surface_container, raw, 0.02);
            self.surface_container_high = blend(self.surface_container_high, raw, 0.08);
            self.surface_container_highest = blend(self.surface_container_highest, raw, 0.11);
            self.surface_disabled = blend(self.surface_disabled, raw, 0.03);
            self.outline = blend(self.outline, raw, 0.16);
            self.outline_variant = blend(self.outline_variant, raw, 0.12);
            self.divider = blend(self.divider, raw, 0.12);

            let deep = if luma > 0.85 {
                blend(raw, 0x000000, 0.52)
            } else if luma > 0.65 {
                blend(raw, 0x000000, 0.35)
            } else {
                blend(raw, 0x000000, 0.14)
            };
            self.primary = deep;
            self.accent_cta = deep;
            self.accent_cta_hover = blend(deep, 0x000000, 0.12);
            self.accent_cta_pressed = blend(deep, 0x000000, 0.22);
            self.primary_container = blend(0xFFFFFF, raw, 0.16);
            self.primary_hover = blend(0xFFFFFF, raw, 0.26);
            self.on_primary_container = blend(deep, 0x000000, 0.24);
            let on_cta = if relative_luma(deep) > 0.52 {
                0x0A0A0C
            } else {
                0xFFFFFF
            };
            self.on_primary = on_cta;
            self.on_accent_cta = on_cta;
        }
        self
    }

    /// Derive accent/container/hover tones for the active ACPI profile.
    pub fn with_profile_accent(self, profile_id: Option<i64>) -> Self {
        let accent = profile_id.and_then(|pid| {
            PROFILE_ACCENTS
                .iter()
                .find(|&&(id, _)| id == pid)
                .map(|&(_, c)| c)
        });
        self.with_accent_color(accent)
    }

    pub const fn tone(&self, tone: Tone) -> ToneColors {
        match tone {
            Tone::Success => self.success,
            Tone::Gated => self.gated,
            Tone::Warning => self.warning,
            Tone::Error => self.error,
            Tone::Info => self.info,
            Tone::Neutral => ToneColors {
                fg: self.text_secondary,
                container: self.surface_container_high,
                border: self.outline_variant,
            },
        }
    }
}

/// Linear RGB blend of `base` toward `target` by `t` in `[0.0, 1.0]`.
fn blend(base: u32, target: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |shift: u32| -> u32 {
        let a = ((base >> shift) & 0xFF) as f32;
        let b = ((target >> shift) & 0xFF) as f32;
        ((a + (b - a) * t).round() as u32).clamp(0, 255)
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

/// Parse a `"#rrggbb"` (or `"rrggbb"`) hex color into a packed RGB value.
fn parse_hex_rgb(s: &str) -> Option<u32> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

/// Resolve the active profile's configured hex color from `profile_rgb_map`
/// (supporting `"#rrggbb"` strings or `{"hex": "#rrggbb"}` objects),
/// falling back to `PROFILE_ACCENTS`.
pub fn resolve_profile_accent(cfg: &JsonValue, profile_id: i64) -> Option<u32> {
    if let Some(JsonValue::Object(pairs)) = cfg.get("profile_rgb_map") {
        let key = profile_id.to_string();
        for (k, v) in pairs {
            if k == &key {
                let hex = v.get_str("hex").or(match v {
                    JsonValue::Str(s) => Some(s.as_str()),
                    _ => None,
                });
                if let Some(col) = hex.and_then(parse_hex_rgb) {
                    return Some(col);
                }
            }
        }
    }
    PROFILE_ACCENTS
        .iter()
        .find(|&&(id, _)| id == profile_id)
        .map(|&(_, c)| c)
}

/// Perceptual brightness of a packed RGB color in `[0.0, 1.0]`.
fn relative_luma(c: u32) -> f32 {
    let r = ((c >> 16) & 0xFF) as f32;
    let g = ((c >> 8) & 0xFF) as f32;
    let b = (c & 0xFF) as f32;
    (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0
}

/// Synchronize `gpui_component::Theme` whenever dark/light mode or active
/// profile accent changes. Call from event handlers / appearance observers,
/// never inside `Render::render`.
pub fn sync_gpui_component_theme(
    dark: bool,
    accent: Option<u32>,
    last_key: &mut Option<(bool, Option<u32>)>,
    cx: &mut App,
) {
    let key = (dark, accent);
    if *last_key == Some(key) {
        return;
    }
    if last_key.map(|(d, _)| d) != Some(dark) {
        gpui_component::Theme::change(
            if dark {
                gpui_component::ThemeMode::Dark
            } else {
                gpui_component::ThemeMode::Light
            },
            None,
            cx,
        );
    }
    let t = ThemeTokens::for_mode(dark).with_accent_color(accent);
    let hsla = |hex: u32| -> gpui::Hsla { gpui::rgb(hex).into() };
    let theme = gpui_component::Theme::global_mut(cx);
    macro_rules! apply_palette {
        ($c:expr) => {
            $c.primary = hsla(t.primary);
            $c.primary_hover = hsla(t.accent_cta_hover);
            $c.primary_active = hsla(t.accent_cta_pressed);
            $c.primary_foreground = hsla(t.on_primary);
            $c.button_primary = hsla(t.accent_cta);
            $c.button_primary_hover = hsla(t.accent_cta_hover);
            $c.button_primary_active = hsla(t.accent_cta_pressed);
            $c.button_primary_foreground = hsla(t.on_accent_cta);
            $c.slider_bar = hsla(t.primary);
            $c.slider_thumb = hsla(t.primary);
            $c.switch = hsla(t.surface_container_highest);
            $c.switch_thumb = hsla(0xFFFFFF);
            $c.accent = hsla(t.primary_container);
            $c.accent_foreground = hsla(t.on_primary_container);
            $c.ring = hsla(t.primary);
            $c.border = hsla(t.outline_variant);
            $c.input = hsla(t.outline);
            $c.secondary = hsla(t.surface_container_high);
            $c.secondary_hover = hsla(t.surface_container_highest);
            $c.secondary_foreground = hsla(t.text_primary);
            $c.background = hsla(t.surface);
            $c.foreground = hsla(t.text_primary);
            $c.muted = hsla(t.surface_container_high);
            $c.muted_foreground = hsla(t.text_muted);
        };
    }
    apply_palette!(theme.colors);
    theme.tokens.primary = hsla(t.primary).into();
    theme.tokens.primary_hover = hsla(t.accent_cta_hover).into();
    theme.tokens.primary_active = hsla(t.accent_cta_pressed).into();
    theme.tokens.primary_foreground = hsla(t.on_primary).into();
    theme.tokens.slider_bar = hsla(t.primary).into();
    theme.tokens.slider_thumb = hsla(t.primary).into();
    theme.tokens.switch = hsla(t.surface_container_highest).into();
    theme.tokens.switch_thumb = hsla(0xFFFFFF).into();
    theme.tokens.accent = hsla(t.primary_container).into();
    theme.tokens.accent_foreground = hsla(t.on_primary_container).into();
    theme.tokens.ring = hsla(t.primary).into();
    theme.tokens.border = hsla(t.outline_variant).into();
    theme.tokens.input = hsla(t.outline).into();
    theme.tokens.secondary = hsla(t.surface_container_high).into();
    theme.tokens.secondary_hover = hsla(t.surface_container_highest).into();
    theme.tokens.secondary_foreground = hsla(t.text_primary).into();
    theme.tokens.background = hsla(t.surface).into();
    theme.tokens.foreground = hsla(t.text_primary).into();
    theme.tokens.muted = hsla(t.surface_container_high).into();
    theme.tokens.muted_foreground = hsla(t.text_muted).into();
    *last_key = Some(key);
}

/// Legacy flat palette kept for source compatibility with existing page views
/// while they migrate to `ThemeTokens`.
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: u32,
    pub surface: u32,
    pub card: u32,
    pub border: u32,
    pub text: u32,
    pub sub: u32,
    pub muted: u32,
    pub active_bg: u32,
    pub active_text: u32,
    pub err_bg: u32,
    pub err_text: u32,
    pub success_fg: u32,
    pub success_bg: u32,
    pub gated_fg: u32,
    pub gated_bg: u32,
    pub warning_fg: u32,
    pub warning_bg: u32,
    pub error_fg: u32,
    pub error_bg2: u32,
    pub info_fg: u32,
    pub info_bg: u32,
}

impl Palette {
    pub const fn from_tokens(t: &ThemeTokens) -> Self {
        Self {
            bg: t.surface,
            surface: t.surface_container_low,
            card: t.surface_container,
            border: t.outline,
            text: t.text_primary,
            sub: t.text_secondary,
            muted: t.text_muted,
            active_bg: t.primary_container,
            active_text: t.on_primary_container,
            err_bg: t.error.container,
            err_text: t.error.fg,
            success_fg: t.success.fg,
            success_bg: t.success.container,
            gated_fg: t.gated.fg,
            gated_bg: t.gated.container,
            warning_fg: t.warning.fg,
            warning_bg: t.warning.container,
            error_fg: t.error.fg,
            error_bg2: t.error.container,
            info_fg: t.info.fg,
            info_bg: t.info.container,
        }
    }

    pub const fn dark() -> Self {
        Self::from_tokens(&ThemeTokens::dark())
    }

    pub const fn light() -> Self {
        Self::from_tokens(&ThemeTokens::light())
    }
}
