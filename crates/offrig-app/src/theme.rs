//! Theme-aware WCAG 2.2 AA color palette, minimum target sizing, and contrast checks.

use eframe::egui::{self, Color32, RichText, Stroke};

/// WCAG 2.2 SC 2.5.8 minimum target height in logical pixels.
pub const MIN_TARGET_HEIGHT: f32 = 24.0;

/// WCAG 2.2 AA contrast threshold for normal-sized text and controls.
#[cfg(test)]
pub const WCAG_AA_TEXT: f64 = 4.5;

/// WCAG 2.2 SC 1.4.11 contrast threshold for UI components, borders, and focus rings.
#[cfg(test)]
pub const WCAG_AA_NON_TEXT: f64 = 3.0;

/// Semantic color palette guaranteed to achieve >= 4.5:1 text contrast and >= 3.0:1
/// non-text contrast against its corresponding Light or Dark egui surfaces.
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
    pub focus_ring: Color32,
    pub input_border: Color32,
    pub progress_fill: Color32,
    pub progress_text: Color32,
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
        focus_ring: Color32::from_rgb(103, 232, 249),
        input_border: Color32::from_gray(125),
        progress_fill: Color32::from_rgb(14, 116, 144),
        progress_text: Color32::WHITE,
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
        focus_ring: Color32::from_rgb(8, 51, 68),
        input_border: Color32::from_gray(115),
        progress_fill: Color32::from_rgb(48, 148, 180),
        progress_text: Color32::BLACK,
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
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.input_border);
    style.visuals.weak_text_color = Some(p.secondary);
    style.visuals.warn_fg_color = p.warn;
    style.visuals.error_fg_color = p.bad;
}

/// Draw a high-contrast (>= 3.0:1) keyboard focus ring outside `rect`.
pub fn draw_focus_ring(ui: &egui::Ui, rect: egui::Rect, palette: Palette) {
    ui.painter().rect_stroke(
        rect.expand(2.0),
        egui::CornerRadius::same(4),
        Stroke::new(2.0, palette.focus_ring),
        egui::StrokeKind::Outside,
    );
}

/// High-contrast destructive action button (`Shut down`, `Terminate`) with explicit
/// foreground, fill, and border stroke achieving >= 4.5:1 text contrast in both themes.
pub fn destructive_button<'a>(label: &'a str, palette: Palette) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(palette.destructive_fg).strong())
        .fill(palette.destructive_bg)
        .stroke(Stroke::new(1.0, palette.destructive_border))
}

/// Render a destructive action button and preserve a visible high-contrast focus ring
/// when it holds keyboard focus (WCAG 2.2 SC 2.4.7 / 1.4.11).
pub fn add_destructive_button(ui: &mut egui::Ui, label: &str, palette: Palette) -> egui::Response {
    let response = ui.add(destructive_button(label, palette));
    if response.has_focus() {
        draw_focus_ring(ui, response.rect, palette);
    }
    response
}

/// Accessible progress bar whose fill vs track achieves >= 3.0:1 contrast and whose label
/// achieves >= 4.5:1 contrast against both fill and track in dark and light themes.
pub fn progress_bar(progress: f32, text: impl Into<String>, palette: Palette) -> egui::ProgressBar {
    egui::ProgressBar::new(progress)
        .fill(palette.progress_fill)
        .text(RichText::new(text.into()).color(palette.progress_text))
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

        // TextEdit / inactive control border stroke (>= 1px, >= 3.0:1 vs panel & input bg).
        let inactive_stroke = style.visuals.widgets.inactive.bg_stroke;
        assert!(inactive_stroke.width >= 1.0, "dark inactive border missing");
        assert!(
            contrast_ratio(inactive_stroke.color, style.visuals.panel_fill) >= WCAG_AA_NON_TEXT,
            "dark input border vs panel contrast < {WCAG_AA_NON_TEXT}:1"
        );
        assert!(
            contrast_ratio(inactive_stroke.color, style.visuals.text_edit_bg_color())
                >= WCAG_AA_NON_TEXT,
            "dark input border vs text_edit_bg contrast < {WCAG_AA_NON_TEXT}:1"
        );

        // Focus ring contrast (>= 3.0:1 vs panel and destructive fill).
        assert!(
            contrast_ratio(p.focus_ring, style.visuals.panel_fill) >= WCAG_AA_NON_TEXT,
            "dark focus ring vs panel contrast < {WCAG_AA_NON_TEXT}:1"
        );
        assert!(
            contrast_ratio(p.focus_ring, p.destructive_bg) >= WCAG_AA_NON_TEXT,
            "dark focus ring vs destructive_bg contrast < {WCAG_AA_NON_TEXT}:1"
        );

        // Progress bar fill vs track (>= 3.0:1) and label vs both fill & track (>= 4.5:1).
        let track = style.visuals.extreme_bg_color;
        assert!(
            contrast_ratio(p.progress_fill, track) >= WCAG_AA_NON_TEXT,
            "dark progress fill vs track contrast < {WCAG_AA_NON_TEXT}:1"
        );
        assert!(
            contrast_ratio(p.progress_text, p.progress_fill) >= WCAG_AA_TEXT,
            "dark progress text vs fill contrast < {WCAG_AA_TEXT}:1"
        );
        assert!(
            contrast_ratio(p.progress_text, track) >= WCAG_AA_TEXT,
            "dark progress text vs track contrast < {WCAG_AA_TEXT}:1"
        );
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

        // TextEdit / inactive control border stroke (>= 1px, >= 3.0:1 vs panel & input bg).
        let inactive_stroke = style.visuals.widgets.inactive.bg_stroke;
        assert!(
            inactive_stroke.width >= 1.0,
            "light inactive border missing"
        );
        assert!(
            contrast_ratio(inactive_stroke.color, style.visuals.panel_fill) >= WCAG_AA_NON_TEXT,
            "light input border vs panel contrast < {WCAG_AA_NON_TEXT}:1"
        );
        assert!(
            contrast_ratio(inactive_stroke.color, style.visuals.text_edit_bg_color())
                >= WCAG_AA_NON_TEXT,
            "light input border vs text_edit_bg contrast < {WCAG_AA_NON_TEXT}:1"
        );

        // Focus ring contrast (>= 3.0:1 vs panel).
        assert!(
            contrast_ratio(p.focus_ring, style.visuals.panel_fill) >= WCAG_AA_NON_TEXT,
            "light focus ring vs panel contrast < {WCAG_AA_NON_TEXT}:1"
        );

        // Progress bar fill vs track (>= 3.0:1) and label vs both fill & track (>= 4.5:1).
        let track = style.visuals.extreme_bg_color;
        assert!(
            contrast_ratio(p.progress_fill, track) >= WCAG_AA_NON_TEXT,
            "light progress fill vs track contrast < {WCAG_AA_NON_TEXT}:1"
        );
        assert!(
            contrast_ratio(p.progress_text, p.progress_fill) >= WCAG_AA_TEXT,
            "light progress text vs fill contrast < {WCAG_AA_TEXT}:1"
        );
        assert!(
            contrast_ratio(p.progress_text, track) >= WCAG_AA_TEXT,
            "light progress text vs track contrast < {WCAG_AA_TEXT}:1"
        );
    }

    fn contains_focus_ring_stroke(shape: &egui::Shape, expected: Stroke) -> bool {
        match shape {
            egui::Shape::Rect(r) => r.stroke == expected,
            egui::Shape::Vec(v) => v.iter().any(|s| contains_focus_ring_stroke(s, expected)),
            _ => false,
        }
    }

    #[test]
    fn destructive_button_draws_high_contrast_focus_ring_when_focused() {
        for (theme, dark_mode) in [(egui::Theme::Dark, true), (egui::Theme::Light, false)] {
            let ctx = egui::Context::default();
            ctx.set_theme(theme);
            let palette = Palette::for_dark_mode(dark_mode);
            let expected = Stroke::new(2.0, palette.focus_ring);

            // Frame 1: unfocused -> no focus ring painted; request focus for frame 2.
            let mut out_unfocused = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let resp = add_destructive_button(ui, "Terminate", palette);
                    resp.request_focus();
                });
            });
            out_unfocused.textures_delta.clear();
            assert!(
                !out_unfocused
                    .shapes
                    .iter()
                    .any(|cs| contains_focus_ring_stroke(&cs.shape, expected)),
                "{theme:?} unfocused destructive button must not paint a focus ring"
            );

            // Frame 2: focused -> 2px high-contrast focus ring is painted.
            let mut out_focused = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = add_destructive_button(ui, "Terminate", palette);
                });
            });
            out_focused.textures_delta.clear();
            assert!(
                out_focused
                    .shapes
                    .iter()
                    .any(|cs| contains_focus_ring_stroke(&cs.shape, expected)),
                "{theme:?} focused destructive button must paint a high-contrast focus ring"
            );
        }
    }
}
