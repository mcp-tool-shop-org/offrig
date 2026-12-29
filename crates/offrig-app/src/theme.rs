//! Theme-aware WCAG 2.2 AA color palette, minimum target sizing, and contrast checks.

use eframe::egui::{self, Color32, RichText, Stroke};

/// WCAG 2.2 SC 2.5.8 minimum target height in logical pixels.
pub const MIN_TARGET_HEIGHT: f32 = 24.0;

/// WCAG 2.2 AA contrast threshold for normal-sized text and controls.
#[cfg(test)]
pub const WCAG_AA_TEXT: f64 = 4.5;

/// Semantic color palette guaranteed to achieve >= 4.5:1 contrast against its
/// corresponding Light or Dark egui surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub primary: Color32,
    pub secondary: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub bad: Color32,
    pub destructive_fg: Color32,
    pub destructive_bg: Color32,
    pub destructive_border: Color32,
}

impl Palette {
    /// Dark-mode palette against `Visuals::dark()` surfaces (`panel_fill = #1b1b1b`,
    /// `extreme_bg_color = #0a0a0a`, striped rows `#202020`).
    pub const DARK: Self = Self {
        primary: Color32::from_gray(215),
        secondary: Color32::from_gray(158),
        ok: Color32::from_rgb(92, 214, 134),
        warn: Color32::from_rgb(245, 196, 81),
        bad: Color32::from_rgb(255, 128, 120),
        destructive_fg: Color32::WHITE,
        destructive_bg: Color32::from_rgb(185, 28, 28),
        destructive_border: Color32::from_rgb(248, 128, 120),
    };

    /// Light-mode palette against `Visuals::light()` surfaces (`panel_fill = #f8f8f8`,
    /// `extreme_bg_color = #ffffff`, subtle striped rows `#eeeeee`).
    pub const LIGHT: Self = Self {
        primary: Color32::from_gray(45),
        secondary: Color32::from_gray(96),
        ok: Color32::from_rgb(12, 108, 48),
        warn: Color32::from_rgb(148, 82, 0),
        bad: Color32::from_rgb(185, 28, 28),
        destructive_fg: Color32::WHITE,
        destructive_bg: Color32::from_rgb(179, 24, 24),
        destructive_border: Color32::from_rgb(132, 16, 16),
    };

    pub const fn for_dark_mode(dark_mode: bool) -> Self {
        if dark_mode { Self::DARK } else { Self::LIGHT }
    }

    pub fn for_ui(ui: &egui::Ui) -> Self {
        Self::for_dark_mode(ui.visuals().dark_mode)
    }
}

/// Apply accessible target sizing and theme-aware contrast colors to an egui [`egui::Style`].
pub fn configure_style(style: &mut egui::Style) {
    let p = Palette::for_dark_mode(style.visuals.dark_mode);
    style.spacing.interact_size.y = style.spacing.interact_size.y.max(MIN_TARGET_HEIGHT);
    style.visuals.widgets.noninteractive.fg_stroke.color = p.primary;
    style.visuals.weak_text_color = Some(p.secondary);
    style.visuals.warn_fg_color = p.warn;
    style.visuals.error_fg_color = p.bad;
}

/// High-contrast destructive action button (`Shut down`, `Terminate`) with explicit
/// foreground, fill, and border stroke achieving >= 4.5:1 text contrast in both themes.
pub fn destructive_button<'a>(label: &'a str, palette: Palette) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(palette.destructive_fg).strong())
        .fill(palette.destructive_bg)
        .stroke(Stroke::new(1.0, palette.destructive_border))
}

/// Linearize one 8-bit sRGB channel per WCAG 2.2.
#[cfg(test)]
fn linearize_channel(c: u8) -> f64 {
    let s = f64::from(c) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Relative luminance in `[0.0, 1.0]` per WCAG 2.2.
#[cfg(test)]
pub fn relative_luminance(c: Color32) -> f64 {
    0.2126 * linearize_channel(c.r())
        + 0.7152 * linearize_channel(c.g())
        + 0.0722 * linearize_channel(c.b())
}

/// WCAG 2.2 contrast ratio between two opaque sRGB colors, in `[1.0, 21.0]`.
#[cfg(test)]
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luminance_and_contrast_follow_wcag_bounds() {
        assert!((relative_luminance(Color32::BLACK) - 0.0).abs() < 1e-12);
        assert!((relative_luminance(Color32::WHITE) - 1.0).abs() < 1e-12);
        assert!((contrast_ratio(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 1e-9);
        assert!(
            (contrast_ratio(Color32::from_gray(128), Color32::from_gray(128)) - 1.0).abs() < 1e-9
        );
    }

    #[test]
    fn dark_mode_palette_and_style_meet_wcag_aa() {
        let mut style = egui::Style {
            visuals: egui::Visuals::dark(),
            ..Default::default()
        };
        configure_style(&mut style);
        assert!(style.spacing.interact_size.y >= MIN_TARGET_HEIGHT);

        let p = Palette::for_dark_mode(true);
        let surfaces = [
            ("panel_fill", style.visuals.panel_fill),
            ("window_fill", style.visuals.window_fill),
            ("striped_row", Color32::from_gray(32)),
        ];

        for (surface_name, bg) in surfaces {
            for (color_name, fg) in [
                ("primary", p.primary),
                ("secondary", p.secondary),
                ("ok", p.ok),
                ("warn", p.warn),
                ("bad", p.bad),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= WCAG_AA_TEXT,
                    "dark {color_name} on {surface_name}: {ratio:.2}:1 < {WCAG_AA_TEXT}:1"
                );
            }
        }

        // Hint text uses weak_text_color() against text_edit_bg_color().
        let hint_ratio = contrast_ratio(
            style.visuals.weak_text_color(),
            style.visuals.text_edit_bg_color(),
        );
        assert!(
            hint_ratio >= WCAG_AA_TEXT,
            "dark hint text contrast {hint_ratio:.2}:1 < {WCAG_AA_TEXT}:1"
        );

        // Destructive button text on fill (>= 4.5:1) and border on panel (>= 3.0:1).
        let destructive_ratio = contrast_ratio(p.destructive_fg, p.destructive_bg);
        assert!(
            destructive_ratio >= WCAG_AA_TEXT,
            "dark destructive button contrast {destructive_ratio:.2}:1 < {WCAG_AA_TEXT}:1"
        );
        let border_ratio = contrast_ratio(p.destructive_border, style.visuals.panel_fill);
        assert!(
            border_ratio >= 3.0,
            "dark destructive border contrast {border_ratio:.2}:1 < 3.0:1"
        );

        // Normal button states against their fills.
        for (state_name, w) in [
            ("inactive", style.visuals.widgets.inactive),
            ("hovered", style.visuals.widgets.hovered),
            ("active", style.visuals.widgets.active),
        ] {
            let ratio = contrast_ratio(w.fg_stroke.color, w.weak_bg_fill);
            assert!(
                ratio >= WCAG_AA_TEXT,
                "dark button {state_name} contrast {ratio:.2}:1 < {WCAG_AA_TEXT}:1"
            );
        }
    }

    #[test]
    fn light_mode_palette_and_style_meet_wcag_aa() {
        let mut style = egui::Style {
            visuals: egui::Visuals::light(),
            ..Default::default()
        };
        configure_style(&mut style);
        assert!(style.spacing.interact_size.y >= MIN_TARGET_HEIGHT);

        let p = Palette::for_dark_mode(false);
        let surfaces = [
            ("panel_fill", style.visuals.panel_fill),
            ("window_fill", style.visuals.window_fill),
            ("striped_row", Color32::from_gray(238)),
        ];

        for (surface_name, bg) in surfaces {
            for (color_name, fg) in [
                ("primary", p.primary),
                ("secondary", p.secondary),
                ("ok", p.ok),
                ("warn", p.warn),
                ("bad", p.bad),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= WCAG_AA_TEXT,
                    "light {color_name} on {surface_name}: {ratio:.2}:1 < {WCAG_AA_TEXT}:1"
                );
            }
        }

        // Hint text uses weak_text_color() against text_edit_bg_color().
        let hint_ratio = contrast_ratio(
            style.visuals.weak_text_color(),
            style.visuals.text_edit_bg_color(),
        );
        assert!(
            hint_ratio >= WCAG_AA_TEXT,
            "light hint text contrast {hint_ratio:.2}:1 < {WCAG_AA_TEXT}:1"
        );

        // Destructive button text on fill (>= 4.5:1) and fill/border on panel (>= 3.0:1).
        let destructive_ratio = contrast_ratio(p.destructive_fg, p.destructive_bg);
        assert!(
            destructive_ratio >= WCAG_AA_TEXT,
            "light destructive button contrast {destructive_ratio:.2}:1 < {WCAG_AA_TEXT}:1"
        );
        let bg_ratio = contrast_ratio(p.destructive_bg, style.visuals.panel_fill);
        assert!(
            bg_ratio >= 3.0,
            "light destructive button surface contrast {bg_ratio:.2}:1 < 3.0:1"
        );
        let border_ratio = contrast_ratio(p.destructive_border, style.visuals.panel_fill);
        assert!(
            border_ratio >= 3.0,
            "light destructive border contrast {border_ratio:.2}:1 < 3.0:1"
        );

        // Normal button states against their fills.
        for (state_name, w) in [
            ("inactive", style.visuals.widgets.inactive),
            ("hovered", style.visuals.widgets.hovered),
            ("active", style.visuals.widgets.active),
        ] {
            let ratio = contrast_ratio(w.fg_stroke.color, w.weak_bg_fill);
            assert!(
                ratio >= WCAG_AA_TEXT,
                "light button {state_name} contrast {ratio:.2}:1 < {WCAG_AA_TEXT}:1"
            );
        }
    }
}
