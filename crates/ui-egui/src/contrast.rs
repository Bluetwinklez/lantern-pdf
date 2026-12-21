//! Colour tokens for the high-contrast scheme, and the WCAG contrast ratio that checks them.
//!
//! Reduced motion is the Animation effects preference (`animation_effects`, system/on/off); the
//! full-screen presenter skips page transitions when it asks for fewer animations.

use egui::Color32;

/// Foreground/background pairs used by chrome that should stay readable in high contrast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct Tokens {
    pub text: Color32,
    pub background: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub warning: Color32,
    pub border: Color32,
}

/// The high-contrast dark token set: every text pair reaches WCAG AAA (7:1), borders 3:1 or more.
#[allow(dead_code)]
pub(crate) const HIGH_CONTRAST: Tokens = Tokens {
    text: Color32::from_rgb(255, 255, 255),
    background: Color32::from_rgb(0, 0, 0),
    accent: Color32::from_rgb(255, 235, 59),
    accent_text: Color32::from_rgb(0, 0, 0),
    warning: Color32::from_rgb(255, 138, 128),
    border: Color32::from_rgb(255, 255, 255),
};

fn linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.039_28 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn luminance(c: Color32) -> f64 {
    0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
}

/// WCAG contrast ratio between two opaque colours, 1.0 (identical) to 21.0 (black on white).
#[allow(dead_code)]
pub(crate) fn ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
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
}
