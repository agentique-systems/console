//! Colours of the block chrome: dark, light and high contrast (spec §4.2, §7.5).
//!
//! Every text colour is listed with the background it is drawn on in
//! [`BlockTheme::text_pairs`], so a test can check each pair against WCAG 2 level AA
//! (4.5 : 1) with [`contrast_ratio`]. Colour is always the third signal after icon and text.

use gpui::Rgba;

use super::status::ColorRole;

/// The colours of block headers, badges, notices and error blocks.
///
/// Choosing and editing themes is a later milestone; this type carries the values and three
/// presets: [`dark`](Self::dark) (the default), [`light`](Self::light) and
/// [`high_contrast`](Self::high_contrast).
#[derive(Debug, Clone, PartialEq)]
pub struct BlockTheme {
    /// Background of a block header and of the collapsed-rows notice.
    pub background: Rgba,
    /// Border of a header, and the line that stands for a generic-output header.
    pub border: Rgba,
    /// Command text and the fallback text of an error block.
    pub text: Rgba,
    /// Secondary text: duration, working directory, row counts, notes.
    pub muted_text: Rgba,
    /// Icon and text of a running command.
    pub status_running: Rgba,
    /// Icon and text of a command that succeeded.
    pub status_succeeded: Rgba,
    /// Icon and text of a command that failed.
    pub status_failed: Rgba,
    /// Icon and text of an interrupted command.
    pub status_interrupted: Rgba,
    /// Icon and text of a command whose exit is unknown.
    pub status_unknown: Rgba,
    /// Text and border of the "unverified" trust badge.
    pub badge_text: Rgba,
    /// Background of the trust badge.
    pub badge_background: Rgba,
    /// Text of the execution-environment tag.
    pub tag_text: Rgba,
    /// Background of the execution-environment tag.
    pub tag_background: Rgba,
    /// Text of an action button.
    pub action_text: Rgba,
    /// Border of the element that has the keyboard focus.
    pub focus_ring: Rgba,
    /// Title and border of an error block.
    pub error_text: Rgba,
    /// Background of an error block.
    pub error_background: Rgba,
}

/// An opaque colour from a `0xRRGGBB` value.
const fn hex(value: u32) -> Rgba {
    Rgba {
        r: ((value >> 16) & 0xff) as f32 / 255.,
        g: ((value >> 8) & 0xff) as f32 / 255.,
        b: (value & 0xff) as f32 / 255.,
        a: 1.,
    }
}

impl BlockTheme {
    /// The built-in dark theme (the default, spec §4.2). It matches the terminal's dark theme
    /// and the placeholder palette of the application shell.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            background: hex(0x181825),
            border: hex(0x45475a),
            text: hex(0xcdd6f4),
            muted_text: hex(0xa6adc8),
            status_running: hex(0x89b4fa),
            status_succeeded: hex(0xa6e3a1),
            status_failed: hex(0xf38ba8),
            status_interrupted: hex(0xf9e2af),
            status_unknown: hex(0xbac2de),
            badge_text: hex(0xf9e2af),
            badge_background: hex(0x3b3320),
            tag_text: hex(0x94e2d5),
            tag_background: hex(0x1f3a3a),
            action_text: hex(0xcdd6f4),
            focus_ring: hex(0x89b4fa),
            error_text: hex(0xf38ba8),
            error_background: hex(0x2a1a22),
        }
    }

    /// The built-in light theme (spec §4.2).
    #[must_use]
    pub fn light() -> Self {
        Self {
            background: hex(0xeff1f5),
            border: hex(0x9ca0b0),
            text: hex(0x4c4f69),
            muted_text: hex(0x5c5f77),
            status_running: hex(0x1e55c8),
            status_succeeded: hex(0x256b1a),
            status_failed: hex(0xb80f30),
            status_interrupted: hex(0x8a4b00),
            status_unknown: hex(0x555872),
            badge_text: hex(0x5c3a00),
            badge_background: hex(0xfbe6b8),
            tag_text: hex(0x0b5c57),
            tag_background: hex(0xcfeeea),
            action_text: hex(0x4c4f69),
            focus_ring: hex(0x1e66f5),
            error_text: hex(0xb80f30),
            error_background: hex(0xfbe3e7),
        }
    }

    /// The built-in high-contrast theme (spec §4.2, §7.5): every text pair is at least 7 : 1
    /// (WCAG 2 level AAA), on black.
    #[must_use]
    pub fn high_contrast() -> Self {
        Self {
            background: hex(0x000000),
            border: hex(0xffffff),
            text: hex(0xffffff),
            muted_text: hex(0xffffff),
            status_running: hex(0x66ccff),
            status_succeeded: hex(0x5cff5c),
            status_failed: hex(0xff8080),
            status_interrupted: hex(0xffe14d),
            status_unknown: hex(0xffffff),
            badge_text: hex(0x000000),
            badge_background: hex(0xffe14d),
            tag_text: hex(0x000000),
            tag_background: hex(0x66ccff),
            action_text: hex(0xffffff),
            focus_ring: hex(0xffff00),
            error_text: hex(0xff8080),
            error_background: hex(0x000000),
        }
    }

    /// The colour of a status with the given role.
    #[must_use]
    pub fn status_color(&self, role: ColorRole) -> Rgba {
        match role {
            ColorRole::Info => self.status_running,
            ColorRole::Success => self.status_succeeded,
            ColorRole::Failure => self.status_failed,
            ColorRole::Warning => self.status_interrupted,
            ColorRole::Neutral => self.status_unknown,
        }
    }

    /// Every pair of text colour and background the chrome draws: `(what, text, background)`.
    /// The elements of this module use exactly these pairs (spec §7.5: sufficient contrast).
    #[must_use]
    pub fn text_pairs(&self) -> [(&'static str, Rgba, Rgba); 13] {
        [
            ("command text", self.text, self.background),
            ("secondary text", self.muted_text, self.background),
            ("status: running", self.status_running, self.background),
            ("status: succeeded", self.status_succeeded, self.background),
            ("status: failed", self.status_failed, self.background),
            ("status: interrupted", self.status_interrupted, self.background),
            ("status: exit unknown", self.status_unknown, self.background),
            ("trust badge", self.badge_text, self.badge_background),
            ("environment tag", self.tag_text, self.tag_background),
            ("action", self.action_text, self.background),
            ("error title", self.error_text, self.error_background),
            ("error text", self.text, self.error_background),
            ("error note", self.muted_text, self.error_background),
        ]
    }
}

impl Default for BlockTheme {
    /// [`BlockTheme::dark`].
    fn default() -> Self {
        Self::dark()
    }
}

/// The relative luminance of an sRGB colour, as WCAG 2 defines it. Alpha is ignored: chrome
/// colours are opaque.
#[must_use]
pub fn relative_luminance(color: Rgba) -> f32 {
    let linear = |component: f32| {
        if component <= 0.04045 {
            component / 12.92
        } else {
            ((component + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// The WCAG 2 contrast ratio of two colours, from 1 (the same luminance) to 21 (black on
/// white). Level AA asks for 4.5 for text and 3 for the parts of a control; level AAA for 7.
#[must_use]
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
    let (a, b) = (relative_luminance(a), relative_luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG 2 level AA for text.
    const AA_TEXT: f32 = 4.5;
    /// WCAG 2 level AA for the visible parts of a control (the focus ring).
    const AA_NON_TEXT: f32 = 3.;
    /// WCAG 2 level AAA for text.
    const AAA_TEXT: f32 = 7.;

    fn presets() -> [(&'static str, BlockTheme); 3] {
        [
            ("dark", BlockTheme::dark()),
            ("light", BlockTheme::light()),
            ("high contrast", BlockTheme::high_contrast()),
        ]
    }

    #[test]
    fn the_contrast_formula_matches_the_wcag_reference_values() {
        let (black, white) = (hex(0x000000), hex(0xffffff));
        assert!((contrast_ratio(black, white) - 21.).abs() < 0.001);
        assert!((contrast_ratio(white, black) - 21.).abs() < 0.001, "the order does not matter");
        assert!((contrast_ratio(white, white) - 1.).abs() < 0.001);
        // Reference values of the WCAG definition: #777777 is the lightest grey that fails AA
        // on white, #767676 the darkest that passes.
        assert!((contrast_ratio(hex(0x777777), white) - 4.478).abs() < 0.01);
        assert!((contrast_ratio(hex(0x767676), white) - 4.542).abs() < 0.01);
        assert!((contrast_ratio(hex(0xff0000), white) - 3.998).abs() < 0.01);
        assert!((relative_luminance(hex(0xff0000)) - 0.2126).abs() < 0.0001);
    }

    /// Required test 7: status and badge text, and every other text the chrome draws, reach
    /// level AA against their background in each preset.
    #[test]
    fn every_text_pair_of_every_preset_meets_wcag_aa() {
        for (name, theme) in presets() {
            for (what, text, background) in theme.text_pairs() {
                let ratio = contrast_ratio(text, background);
                assert!(ratio >= AA_TEXT, "{name}: {what} has contrast {ratio:.2}");
            }
        }
    }

    #[test]
    fn the_high_contrast_preset_meets_wcag_aaa() {
        let theme = BlockTheme::high_contrast();
        for (what, text, background) in theme.text_pairs() {
            let ratio = contrast_ratio(text, background);
            assert!(ratio >= AAA_TEXT, "{what} has contrast {ratio:.2}");
        }
        assert!(contrast_ratio(theme.border, theme.background) >= AAA_TEXT);
    }

    #[test]
    fn the_focus_ring_is_visible_on_the_header() {
        for (name, theme) in presets() {
            let ratio = contrast_ratio(theme.focus_ring, theme.background);
            assert!(ratio >= AA_NON_TEXT, "{name}: the focus ring has contrast {ratio:.2}");
        }
    }

    #[test]
    fn every_status_has_its_own_colour_and_role() {
        let roles = [
            ColorRole::Info,
            ColorRole::Success,
            ColorRole::Failure,
            ColorRole::Warning,
            ColorRole::Neutral,
        ];
        // Colour is the third signal, but it is still a signal: no two states share one.
        for (name, theme) in presets() {
            let colors: Vec<Rgba> = roles.iter().map(|role| theme.status_color(*role)).collect();
            for (index, color) in colors.iter().enumerate() {
                assert!(!colors[..index].contains(color), "{name}: {:?} repeats", roles[index]);
            }
        }
    }

    #[test]
    fn text_pairs_cover_every_status_role() {
        let theme = BlockTheme::dark();
        let pairs = theme.text_pairs();
        for role in [
            ColorRole::Info,
            ColorRole::Success,
            ColorRole::Failure,
            ColorRole::Warning,
            ColorRole::Neutral,
        ] {
            let color = theme.status_color(role);
            assert!(
                pairs
                    .iter()
                    .any(|(_, text, background)| *text == color && *background == theme.background),
                "{role:?} is not in the contrast list"
            );
        }
        assert!(pairs.iter().any(|(_, text, _)| *text == theme.badge_text));
        // The note for the hidden lines of an error block: secondary text on the error
        // background, not on the header background.
        for (name, theme) in presets() {
            let listed = theme.text_pairs().iter().any(|(_, text, background)| {
                *text == theme.muted_text && *background == theme.error_background
            });
            assert!(listed, "{name}: the note of an error block is not in the contrast list");
        }
    }

    #[test]
    fn dark_is_the_default() {
        assert_eq!(BlockTheme::default(), BlockTheme::dark());
        assert_ne!(BlockTheme::dark(), BlockTheme::light());
        assert_ne!(BlockTheme::dark(), BlockTheme::high_contrast());
    }
}
