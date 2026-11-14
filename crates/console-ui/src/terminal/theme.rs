//! Terminal colours: the theme and the resolution of cell colours (spec §5.7, §8.1 item 1).

use gpui::Rgba;

use super::snapshot::{CellAttrs, CellColor};

/// The colours of a terminal region: default foreground and background, the cursor, and the 16
/// ANSI colours. Palette entries `16..=255` are fixed (the xterm colour cube and grey ramp) and
/// are computed by [`resolve_color`].
///
/// Choosing and editing themes is a later milestone; this type only carries the values.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalTheme {
    /// Default foreground ([`CellColor::Default`] used as a foreground).
    pub foreground: Rgba,
    /// Default background. The element does not paint it: the container behind the region does.
    pub background: Rgba,
    /// Fill colour of the cursor.
    pub cursor: Rgba,
    /// Colour of the cluster under a block cursor.
    pub cursor_text: Rgba,
    /// The 16 ANSI colours: 0–7 normal, 8–15 bright.
    pub ansi: [Rgba; 16],
}

/// An opaque colour from 8-bit components.
const fn rgb8(r: u8, g: u8, b: u8) -> Rgba {
    Rgba { r: r as f32 / 255., g: g as f32 / 255., b: b as f32 / 255., a: 1. }
}

/// An opaque colour from a `0xRRGGBB` value.
const fn hex(value: u32) -> Rgba {
    rgb8((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

impl TerminalTheme {
    /// The built-in dark theme. Its default foreground and background match the placeholder
    /// palette of the application shell.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            foreground: hex(0xcdd6f4),
            background: hex(0x1e1e2e),
            cursor: hex(0xf5e0dc),
            cursor_text: hex(0x1e1e2e),
            ansi: [
                hex(0x45475a),
                hex(0xf38ba8),
                hex(0xa6e3a1),
                hex(0xf9e2af),
                hex(0x89b4fa),
                hex(0xf5c2e7),
                hex(0x94e2d5),
                hex(0xbac2de),
                hex(0x585b70),
                hex(0xf7a8bd),
                hex(0xbdebb9),
                hex(0xfbeac4),
                hex(0xa9c8fb),
                hex(0xf8d3ee),
                hex(0xb0eadf),
                hex(0xe6e9f5),
            ],
        }
    }
}

impl Default for TerminalTheme {
    /// [`TerminalTheme::dark`].
    fn default() -> Self {
        Self::dark()
    }
}

/// The six intensity levels of the xterm colour cube.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// Resolves a cell colour to a concrete colour (spec §5.7).
///
/// * [`CellColor::Default`] is the theme's foreground if `is_fg`, else its background.
/// * `Indexed(0..=15)` are the theme's ANSI colours.
/// * `Indexed(16..=231)` is the xterm 6×6×6 cube: index `16 + 36·r + 6·g + b`, each component
///   one of 0, 95, 135, 175, 215, 255.
/// * `Indexed(232..=255)` is the xterm grey ramp: `8 + 10·(index − 232)`.
/// * [`CellColor::Rgb`] passes through.
///
/// `inverse` is not a property of one colour; [`resolve_colors`] applies it to a pair.
#[must_use]
pub fn resolve_color(color: CellColor, theme: &TerminalTheme, is_fg: bool) -> Rgba {
    match color {
        CellColor::Default if is_fg => theme.foreground,
        CellColor::Default => theme.background,
        CellColor::Indexed(index @ 0..=15) => theme.ansi[usize::from(index)],
        CellColor::Indexed(index @ 16..=231) => {
            let index = usize::from(index - 16);
            rgb8(CUBE_LEVELS[index / 36], CUBE_LEVELS[(index / 6) % 6], CUBE_LEVELS[index % 6])
        }
        CellColor::Indexed(index) => {
            let level = 8 + 10 * (index - 232);
            rgb8(level, level, level)
        }
        CellColor::Rgb(r, g, b) => rgb8(r, g, b),
    }
}

/// The colours a run of cells is painted with, after its attributes are applied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedColors {
    /// Colour of the glyphs and of underline and strikethrough.
    pub fg: Rgba,
    /// Colour of the background rectangle; `None` when the cells show the default background
    /// and so paint nothing.
    pub bg: Option<Rgba>,
}

/// How far a `dim` foreground moves towards the background it is drawn on.
const DIM_MIX: f32 = 0.5;

/// Resolves the colours of a run of cells and applies `inverse` and `dim` (spec §5.7).
///
/// `inverse` swaps the two colours **after** they are resolved, so inverse default-on-default
/// cells show the theme's background on its foreground. `dim` moves the foreground half-way to
/// the background the text is drawn on. `hidden` is not a colour: such text is not painted at
/// all (see [`batch_row`](super::batch_row)).
#[must_use]
pub fn resolve_colors(
    fg: CellColor,
    bg: CellColor,
    attrs: CellAttrs,
    theme: &TerminalTheme,
) -> ResolvedColors {
    let (mut text, background) = if attrs.inverse {
        (resolve_color(bg, theme, false), Some(resolve_color(fg, theme, true)))
    } else {
        let background = (bg != CellColor::Default).then(|| resolve_color(bg, theme, false));
        (resolve_color(fg, theme, true), background)
    };
    if attrs.dim {
        text = mix(text, background.unwrap_or(theme.background), DIM_MIX);
    }
    ResolvedColors { fg: text, bg: background }
}

/// `from` moved towards `to` by `amount` (0 = `from`, 1 = `to`), per component.
fn mix(from: Rgba, to: Rgba, amount: f32) -> Rgba {
    let lerp = |a: f32, b: f32| a + (b - a) * amount;
    Rgba { r: lerp(from.r, to.r), g: lerp(from.g, to.g), b: lerp(from.b, to.b), a: from.a }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 8-bit components of an opaque colour.
    fn bytes(color: Rgba) -> (u8, u8, u8) {
        assert_eq!(color.a, 1., "terminal colours are opaque");
        let byte = |component: f32| (component * 255.).round() as u8;
        (byte(color.r), byte(color.g), byte(color.b))
    }

    fn indexed(index: u8) -> (u8, u8, u8) {
        bytes(resolve_color(CellColor::Indexed(index), &TerminalTheme::dark(), true))
    }

    #[test]
    fn default_color_depends_on_the_side() {
        let theme = TerminalTheme::dark();
        assert_eq!(resolve_color(CellColor::Default, &theme, true), theme.foreground);
        assert_eq!(resolve_color(CellColor::Default, &theme, false), theme.background);
        assert_ne!(theme.foreground, theme.background);
    }

    #[test]
    fn the_first_16_entries_come_from_the_theme() {
        let mut theme = TerminalTheme::dark();
        // Distinct values, so an off-by-one in the lookup cannot pass.
        for (index, slot) in theme.ansi.iter_mut().enumerate() {
            *slot = rgb8(index as u8, 100 + index as u8, 200);
        }
        for index in 0..16u8 {
            for is_fg in [true, false] {
                let color = resolve_color(CellColor::Indexed(index), &theme, is_fg);
                assert_eq!(bytes(color), (index, 100 + index, 200), "ANSI colour {index}");
            }
        }
    }

    #[test]
    fn color_cube_has_the_xterm_values() {
        // Corners and known entries of the xterm 256-colour table.
        assert_eq!(indexed(16), (0, 0, 0));
        assert_eq!(indexed(17), (0, 0, 95));
        assert_eq!(indexed(21), (0, 0, 255));
        assert_eq!(indexed(22), (0, 95, 0));
        assert_eq!(indexed(46), (0, 255, 0));
        assert_eq!(indexed(52), (95, 0, 0));
        assert_eq!(indexed(67), (95, 135, 175));
        assert_eq!(indexed(110), (135, 175, 215));
        assert_eq!(indexed(196), (255, 0, 0));
        assert_eq!(indexed(208), (255, 135, 0));
        assert_eq!(indexed(226), (255, 255, 0));
        assert_eq!(indexed(231), (255, 255, 255));
    }

    #[test]
    fn color_cube_follows_the_xterm_formula_for_every_entry() {
        for r in 0..6u8 {
            for g in 0..6u8 {
                for b in 0..6u8 {
                    let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
                    assert_eq!(
                        indexed(16 + 36 * r + 6 * g + b),
                        (level(r), level(g), level(b)),
                        "cube entry r={r} g={g} b={b}"
                    );
                }
            }
        }
    }

    #[test]
    fn grey_ramp_has_the_xterm_values() {
        assert_eq!(indexed(232), (8, 8, 8));
        assert_eq!(indexed(233), (18, 18, 18));
        assert_eq!(indexed(243), (118, 118, 118));
        assert_eq!(indexed(244), (128, 128, 128));
        assert_eq!(indexed(255), (238, 238, 238));
        for step in 0..24u8 {
            let level = 8 + 10 * step;
            assert_eq!(indexed(232 + step), (level, level, level));
        }
    }

    #[test]
    fn rgb_passes_through() {
        let theme = TerminalTheme::dark();
        for is_fg in [true, false] {
            let color = resolve_color(CellColor::Rgb(1, 128, 254), &theme, is_fg);
            assert_eq!(bytes(color), (1, 128, 254));
        }
    }

    #[test]
    fn plain_cells_have_no_background_rectangle() {
        let theme = TerminalTheme::dark();
        let colors =
            resolve_colors(CellColor::Default, CellColor::Default, CellAttrs::default(), &theme);
        assert_eq!(colors, ResolvedColors { fg: theme.foreground, bg: None });

        let colors = resolve_colors(
            CellColor::Indexed(1),
            CellColor::Rgb(10, 20, 30),
            CellAttrs::default(),
            &theme,
        );
        assert_eq!(colors.fg, theme.ansi[1]);
        assert_eq!(colors.bg.map(bytes), Some((10, 20, 30)));
    }

    #[test]
    fn inverse_swaps_the_resolved_colors() {
        let theme = TerminalTheme::dark();
        let inverse = CellAttrs { inverse: true, ..CellAttrs::default() };

        // Default on default: the swap happens after resolution, so the text takes the
        // theme background and the rectangle the theme foreground.
        let colors = resolve_colors(CellColor::Default, CellColor::Default, inverse, &theme);
        assert_eq!(colors, ResolvedColors { fg: theme.background, bg: Some(theme.foreground) });

        let colors =
            resolve_colors(CellColor::Indexed(2), CellColor::Rgb(1, 2, 3), inverse, &theme);
        assert_eq!(bytes(colors.fg), (1, 2, 3));
        assert_eq!(colors.bg, Some(theme.ansi[2]));
    }

    #[test]
    fn dim_moves_the_foreground_half_way_to_its_background() {
        let theme = TerminalTheme::dark();
        let dim = CellAttrs { dim: true, ..CellAttrs::default() };

        let colors =
            resolve_colors(CellColor::Rgb(200, 100, 0), CellColor::Rgb(0, 0, 100), dim, &theme);
        assert_eq!(bytes(colors.fg), (100, 50, 50));
        assert_eq!(colors.bg.map(bytes), Some((0, 0, 100)), "dim leaves the background alone");

        // Without a background rectangle the text is drawn on the theme background.
        let colors = resolve_colors(CellColor::Rgb(255, 255, 255), CellColor::Default, dim, &theme);
        let (r, g, b) = bytes(theme.background);
        let half = |component: u8| ((255. + f32::from(component)) / 2.).round() as u8;
        assert_eq!(bytes(colors.fg), (half(r), half(g), half(b)));
        assert_eq!(colors.bg, None);
    }

    #[test]
    fn dim_applies_after_inverse() {
        let theme = TerminalTheme::dark();
        let attrs = CellAttrs { dim: true, inverse: true, ..CellAttrs::default() };
        let colors =
            resolve_colors(CellColor::Rgb(0, 0, 0), CellColor::Rgb(200, 200, 200), attrs, &theme);
        assert_eq!(colors.bg.map(bytes), Some((0, 0, 0)));
        assert_eq!(bytes(colors.fg), (100, 100, 100));
    }
}
