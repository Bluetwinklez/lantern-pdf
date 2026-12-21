//! Colour tokens for the high-contrast scheme, and the WCAG contrast ratio that checks them.
//!
//! The Preferences ▸ Appearance ▸ High contrast switch applies the token set to the egui visuals
//! ([`apply`]); it is off by default and never follows the system. The framework's own theme is
//! not touched: the app overrides the visuals of its root `Ui` each frame while the switch is on.
//!
//! Reduced motion is the Animation effects preference (`animation_effects`, system/on/off); the
//! full-screen presenter skips page transitions when it asks for fewer animations.

use egui::Color32;

/// Foreground/background pairs used by chrome that should stay readable in high contrast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tokens {
    pub text: Color32,
    pub background: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub warning: Color32,
    pub border: Color32,
    /// Fill behind selected text and selected widgets; `text` and `accent` both read on it.
    pub selection: Color32,
}

/// The high-contrast dark token set: every text pair reaches WCAG AAA (7:1), borders 3:1 or more.
pub(crate) const HIGH_CONTRAST: Tokens = Tokens {
    text: Color32::from_rgb(255, 255, 255),
    background: Color32::from_rgb(0, 0, 0),
    accent: Color32::from_rgb(255, 235, 59),
    accent_text: Color32::from_rgb(0, 0, 0),
    warning: Color32::from_rgb(255, 138, 128),
    border: Color32::from_rgb(255, 255, 255),
    selection: Color32::from_rgb(0, 0, 160),
};

#[cfg(test)]
fn linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.039_28 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

#[cfg(test)]
fn luminance(c: Color32) -> f64 {
    0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
}

/// WCAG contrast ratio between two opaque colours, 1.0 (identical) to 21.0 (black on white).
#[cfg(test)]
pub(crate) fn ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Puts the high-contrast tokens on `visuals`: text, backgrounds, widget borders, the selection and
/// the focus ring (the selection stroke), links and the warning colours.
pub(crate) fn apply(visuals: &mut egui::Visuals) {
    let t = HIGH_CONTRAST;
    let hover = Color32::from_rgb(40, 40, 40);
    visuals.override_text_color = Some(t.text);
    visuals.panel_fill = t.background;
    visuals.window_fill = t.background;
    visuals.extreme_bg_color = t.background;
    visuals.faint_bg_color = t.background;
    visuals.hyperlink_color = t.accent;
    visuals.warn_fg_color = t.warning;
    visuals.error_fg_color = t.warning;
    visuals.selection.bg_fill = t.selection;
    visuals.selection.stroke = egui::Stroke::new(2.0, t.accent);
    let widgets = &mut visuals.widgets;
    for state in [&mut widgets.noninteractive, &mut widgets.inactive, &mut widgets.open] {
        state.bg_fill = t.background;
        state.weak_bg_fill = t.background;
        state.bg_stroke = egui::Stroke::new(1.0, t.border);
        state.fg_stroke = egui::Stroke::new(1.0, t.text);
    }
    widgets.hovered.bg_fill = hover;
    widgets.hovered.weak_bg_fill = hover;
    widgets.hovered.bg_stroke = egui::Stroke::new(2.0, t.accent);
    widgets.hovered.fg_stroke = egui::Stroke::new(1.5, t.text);
    widgets.active.bg_fill = t.accent;
    widgets.active.weak_bg_fill = t.accent;
    widgets.active.bg_stroke = egui::Stroke::new(2.0, t.border);
    widgets.active.fg_stroke = egui::Stroke::new(2.0, t.accent_text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_matches_the_known_extremes() {
        assert!((ratio(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 1e-9);
        assert!((ratio(Color32::WHITE, Color32::WHITE) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn high_contrast_tokens_meet_aaa() {
        let t = HIGH_CONTRAST;
        for (name, fg, bg) in [
            ("text", t.text, t.background),
            ("accent on background", t.accent, t.background),
            ("accent text", t.accent_text, t.accent),
            ("warning", t.warning, t.background),
        ] {
            assert!(ratio(fg, bg) >= 7.0, "{name}: {}", ratio(fg, bg));
        }
        assert!(ratio(t.border, t.background) >= 3.0);
    }

    #[test]
    fn selection_is_readable() {
        let t = HIGH_CONTRAST;
        assert!(ratio(t.text, t.selection) >= 7.0);
        assert!(ratio(t.accent, t.selection) >= 7.0);
    }

    #[test]
    fn applied_visuals_meet_the_ratios() {
        let mut v = egui::Visuals::dark();
        apply(&mut v);
        let text = v.override_text_color.expect("text colour is set");
        assert!(ratio(text, v.panel_fill) >= 7.0);
        assert!(ratio(text, v.window_fill) >= 7.0);
        assert!(ratio(text, v.extreme_bg_color) >= 7.0);
        assert!(ratio(v.hyperlink_color, v.panel_fill) >= 7.0);
        assert!(ratio(v.warn_fg_color, v.panel_fill) >= 7.0);
        assert!(ratio(v.error_fg_color, v.panel_fill) >= 7.0);
        assert!(ratio(text, v.selection.bg_fill) >= 7.0);
        assert!(ratio(v.selection.stroke.color, v.panel_fill) >= 3.0, "focus ring");
        let states = [
            ("noninteractive", v.widgets.noninteractive),
            ("inactive", v.widgets.inactive),
            ("open", v.widgets.open),
            ("hovered", v.widgets.hovered),
            ("active", v.widgets.active),
        ];
        for (name, w) in states {
            assert!(ratio(w.fg_stroke.color, w.bg_fill) >= 7.0, "{name} text");
            assert!(ratio(w.fg_stroke.color, w.weak_bg_fill) >= 7.0, "{name} text on weak fill");
            assert!(ratio(w.bg_stroke.color, v.panel_fill) >= 3.0, "{name} border");
        }
    }
}
