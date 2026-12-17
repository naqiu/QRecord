//! Fluent / Snipping-Tool design tokens. No literal hex outside this module.
//! Spec: docs/03-ui-spec.md §3.3.

use gpui::{Rgba, WindowAppearance};

/// Const 0xRRGGBB → `Rgba` (GPUI's own `rgb` is not const, and the palette is
/// a compile-time constant).
pub const fn rgb(hex: u32) -> Rgba {
    Rgba {
        r: ((hex >> 16) & 0xFF) as f32 / 255.0,
        g: ((hex >> 8) & 0xFF) as f32 / 255.0,
        b: (hex & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
}

/// Alpha colours: 0..=255 components.
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
    Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a as f32 / 255.0,
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // full token set; not every token is consumed by the M0 shell yet
pub struct Theme {
    pub bg_layer: Rgba,
    pub bg_card: Rgba,
    pub bg_subtle: Rgba,
    pub bg_pressed: Rgba,
    pub stroke: Rgba,
    pub stroke_strong: Rgba,
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub text_disabled: Rgba,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub accent_on: Rgba,
    pub accent_tint: Rgba,
    pub danger: Rgba,
    pub recording: Rgba,
    pub success: Rgba,
    pub close_hover: Rgba,
}

/// `Rgba` → Win32 `COLORREF`-friendly `0x00RRGGBB` value.
pub fn rgb_value(color: Rgba) -> u32 {
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

impl Theme {
    pub const fn light() -> Self {
        Self {
            bg_layer: rgb(0xF3F3F3),
            bg_card: rgb(0xFFFFFF),
            bg_subtle: rgba(0, 0, 0, 13),
            bg_pressed: rgba(0, 0, 0, 23),
            stroke: rgb(0xE5E5E5),
            stroke_strong: rgb(0xD1D1D1),
            text_primary: rgb(0x1A1A1A),
            text_secondary: rgb(0x5D5D5D),
            text_disabled: rgb(0x9A9A9A),
            accent: rgb(0x005FB8),
            accent_hover: rgb(0x1975C5),
            accent_on: rgb(0xFFFFFF),
            accent_tint: rgba(0, 95, 184, 31),
            danger: rgb(0xC42B1C),
            recording: rgb(0xE81123),
            success: rgb(0x0F7B0F),
            close_hover: rgb(0xC42B1C),
        }
    }

    /// Fluent dark palette from docs/03-ui-spec.md §3.3.
    pub const fn dark() -> Self {
        Self {
            bg_layer: rgb(0x202020),
            bg_card: rgb(0x2B2B2B),
            bg_subtle: rgba(255, 255, 255, 15),
            bg_pressed: rgba(255, 255, 255, 26),
            stroke: rgb(0x3A3A3A),
            stroke_strong: rgb(0x4A4A4A),
            text_primary: rgb(0xFFFFFF),
            text_secondary: rgb(0xC5C5C5),
            text_disabled: rgb(0x7A7A7A),
            accent: rgb(0x60CDFF),
            accent_hover: rgb(0x7BD7FF),
            accent_on: rgb(0x000000),
            accent_tint: rgba(96, 205, 255, 31),
            danger: rgb(0xFF99A4),
            recording: rgb(0xFF4D5E),
            success: rgb(0x6CCB5F),
            close_hover: rgb(0xC42B1C),
        }
    }

    pub fn is_dark(appearance: WindowAppearance) -> bool {
        matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        )
    }
}
