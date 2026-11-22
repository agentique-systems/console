//! Cell metrics, grid size and the default terminal font (spec §8.2 "Fonts", "DPI").

use std::sync::Arc;

use gpui::{
    App, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Pixels, Size, Window, px,
};

/// The size of one grid cell and where the text baseline sits in it, in logical pixels.
///
/// The metrics depend on the font, the font size and the scale factor of the window, so they
/// are measured again when any of them changes (spec §8.2 "DPI": moving a window between
/// monitors re-lays out).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellMetrics {
    /// Width of a cell: the advance of the font's `m`. It is not rounded: with the font's own
    /// advance, shaping already puts every glyph of that font on its cell.
    pub cell_width: Pixels,
    /// Height of a row: ascent plus descent, rounded up to whole device pixels so that rows
    /// tile without seams.
    pub line_height: Pixels,
    /// Distance from the top of a row to the text baseline, on a whole device pixel.
    pub baseline: Pixels,
}

impl CellMetrics {
    /// Measures `font` at `font_size` in `window` (spec §8.2).
    ///
    /// If the font has no `m` glyph, the cell is 0.6 em wide.
    #[must_use]
    pub fn measure(font: &Font, font_size: Pixels, window: &mut Window) -> CellMetrics {
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(font);
        let advance = text_system.em_advance(font_id, font_size).unwrap_or(font_size * 0.6);
        let ascent = text_system.ascent(font_id, font_size);
        let descent = text_system.descent(font_id, font_size);
        Self::from_font(advance, ascent, descent, window.scale_factor())
    }

    /// Computes the metrics from a font's advance, ascent and descent at one scale factor.
    ///
    /// The sign of `descent` is ignored: platform text systems disagree on it.
    #[must_use]
    pub fn from_font(advance: Pixels, ascent: Pixels, descent: Pixels, scale_factor: f32) -> Self {
        let scale = if scale_factor > 0. { scale_factor } else { 1. };
        let ascent = f32::from(ascent);
        let descent = f32::from(descent).abs();
        // The small tolerance keeps a height that is already whole (15.000001) from growing.
        let line_height = (((ascent + descent) * scale - 0.01).ceil() / scale).max(1. / scale);
        let padding_top = (line_height - ascent - descent) / 2.;
        let baseline = ((padding_top + ascent) * scale).round() / scale;
        Self {
            cell_width: px(f32::from(advance).max(1.)),
            line_height: px(line_height),
            baseline: px(baseline),
        }
    }
}

/// The grid that fits in `bounds`: `(columns, rows)` (spec §7.6: the size a pane asks
/// for its kernel's terminal).
///
/// Partial cells do not count, and the result is never zero in either direction: a region too
/// small for one cell still reports a 1×1 grid, because a PTY cannot have a zero size.
#[must_use]
pub fn grid_size_for(bounds: Size<Pixels>, metrics: &CellMetrics) -> (u16, u16) {
    (
        cells_that_fit(bounds.width, metrics.cell_width),
        cells_that_fit(bounds.height, metrics.line_height),
    )
}

/// How many whole cells of size `cell` fit in `extent`, at least one.
fn cells_that_fit(extent: Pixels, cell: Pixels) -> u16 {
    let (extent, cell) = (f32::from(extent), f32::from(cell));
    // `80 × 7.7 / 7.7` can come out as 79.99999; the tolerance (a thousandth of a cell) keeps
    // an exact fit exact.
    let count = (extent / cell + 0.001).floor();
    if count.is_nan() || cell <= 0. {
        return 1;
    }
    // In range after the clamp, so the cast is exact.
    count.clamp(1., f32::from(u16::MAX)) as u16
}

/// Monospace families to try for terminal regions, best first (spec §8.2: "Defaults come
/// from fonts that ship with the OS").
#[cfg(target_os = "windows")]
pub const DEFAULT_FONT_FAMILIES: &[&str] = &["Cascadia Mono", "Consolas"];
/// Monospace families to try for terminal regions, best first (spec §8.2: "Defaults come
/// from fonts that ship with the OS").
#[cfg(target_os = "macos")]
pub const DEFAULT_FONT_FAMILIES: &[&str] = &["SF Mono", "Menlo"];
/// Monospace families to try for terminal regions, best first (spec §8.2). GPUI's Linux text
/// system finds fonts by their family name and knows no fontconfig aliases: `monospace` names
/// no font there, and a proportional fallback put in cells reads as spaced-out letters. So the
/// families the distributions ship are named; DejaVu Sans Mono, last, comes with fontconfig's
/// default configuration on Debian, Ubuntu and Fedora.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const DEFAULT_FONT_FAMILIES: &[&str] =
    &["Noto Sans Mono", "Liberation Mono", "Ubuntu Mono", "DejaVu Sans Mono"];

/// The emoji font that ships with the platform (spec §8.2).
#[cfg(target_os = "windows")]
pub const DEFAULT_EMOJI_FAMILY: &str = "Segoe UI Emoji";
/// The emoji font that ships with the platform (spec §8.2).
#[cfg(target_os = "macos")]
pub const DEFAULT_EMOJI_FAMILY: &str = "Apple Color Emoji";
/// The emoji font that ships with the platform (spec §8.2).
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const DEFAULT_EMOJI_FAMILY: &str = "Noto Color Emoji";

/// The first of `candidates` that is in `available`; the last candidate if none is.
///
/// The last candidate is the one every installation of the platform has. If even that is
/// missing, GPUI falls back to its own font stack when the font is resolved.
#[must_use]
pub fn pick_family<'a>(candidates: &[&'a str], available: &[String]) -> &'a str {
    candidates
        .iter()
        .find(|candidate| available.iter().any(|name| name == *candidate))
        .or(candidates.last())
        .copied()
        .unwrap_or("monospace")
}

/// A terminal font of `family`: regular weight, ligatures off, emoji fallback (spec §8.2:
/// "ligatures configurable (off by default in output and live regions); fallback chain for
/// symbols and emoji").
///
/// `calt` and `liga` are both disabled; they are the features that programming fonts build
/// their ligatures from. After the emoji font, the platform's own fallback chain applies.
#[must_use]
pub fn terminal_font(family: &str) -> Font {
    Font {
        family: family.to_owned().into(),
        features: FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0)])),
        fallbacks: Some(FontFallbacks::from_fonts(vec![DEFAULT_EMOJI_FAMILY.to_owned()])),
        weight: FontWeight::NORMAL,
        style: FontStyle::Normal,
    }
}

/// The default terminal font on this machine: the first installed family of
/// [`DEFAULT_FONT_FAMILIES`], as a [`terminal_font`].
///
/// The family is picked once per process: listing the system's fonts can take a moment, and
/// every pane and window asks. A window that is busy while it opens does not answer UI
/// Automation (spec §8.5), so the work is not repeated there.
#[must_use]
pub fn default_terminal_font(cx: &App) -> Font {
    static FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    let family = FAMILY.get_or_init(|| {
        let available = cx.text_system().all_font_names();
        pick_family(DEFAULT_FONT_FAMILIES, &available)
    });
    terminal_font(family)
}

#[cfg(test)]
mod tests {
    use gpui::size;

    use super::*;

    fn metrics(cell_width: f32, line_height: f32) -> CellMetrics {
        CellMetrics {
            cell_width: px(cell_width),
            line_height: px(line_height),
            baseline: px(line_height * 0.8),
        }
    }

    #[test]
    fn grid_size_is_exact_for_round_sizes() {
        assert_eq!(grid_size_for(size(px(640.), px(384.)), &metrics(8., 16.)), (80, 24));
        assert_eq!(grid_size_for(size(px(1600.), px(960.)), &metrics(8., 16.)), (200, 60));
        assert_eq!(grid_size_for(size(px(8.), px(16.)), &metrics(8., 16.)), (1, 1));
    }

    #[test]
    fn grid_size_is_exact_for_fractional_cells_that_fit_exactly() {
        // Real advances are fractional: Consolas at 14 px is about 7.697 px wide.
        for cell_width in [7.697_f32, 7.7, 8.4, 6.6015625, 9.6328125] {
            for cols in [1u16, 2, 79, 80, 81, 132, 200, 500] {
                let width = px(cell_width * f32::from(cols));
                let size = size(width, px(17. * 24.));
                assert_eq!(
                    grid_size_for(size, &metrics(cell_width, 17.)),
                    (cols, 24),
                    "{cols} columns of {cell_width} px"
                );
            }
        }
    }

    #[test]
    fn grid_size_floors_partial_cells() {
        let metrics = metrics(8., 16.);
        assert_eq!(grid_size_for(size(px(647.9), px(399.9)), &metrics), (80, 24));
        assert_eq!(grid_size_for(size(px(639.9), px(383.9)), &metrics), (79, 23));
        assert_eq!(grid_size_for(size(px(15.9), px(31.9)), &metrics), (1, 1));
    }

    #[test]
    fn grid_size_is_never_zero() {
        let metrics8 = metrics(8., 16.);
        assert_eq!(grid_size_for(size(px(0.), px(0.)), &metrics8), (1, 1));
        assert_eq!(grid_size_for(size(px(3.), px(5.)), &metrics8), (1, 1));
        assert_eq!(grid_size_for(size(px(-10.), px(-10.)), &metrics8), (1, 1));
        assert_eq!(grid_size_for(size(px(f32::NAN), px(100.)), &metrics8), (1, 6));
        // Degenerate metrics must not divide by zero.
        assert_eq!(grid_size_for(size(px(100.), px(100.)), &metrics(0., 0.)), (1, 1));
    }

    #[test]
    fn grid_size_saturates_instead_of_overflowing() {
        assert_eq!(
            grid_size_for(size(px(1.0e9), px(1.0e9)), &metrics(1., 1.)),
            (u16::MAX, u16::MAX)
        );
        assert_eq!(
            grid_size_for(size(px(f32::INFINITY), px(16.)), &metrics(8., 16.)),
            (u16::MAX, 1)
        );
    }

    #[test]
    fn line_height_is_rounded_up_to_device_pixels() {
        // Consolas at 14 px: ascent 10.39, descent 3.42 (sum 13.81).
        let at_1x = CellMetrics::from_font(px(7.697), px(10.39), px(3.42), 1.);
        assert_eq!(at_1x.line_height, px(14.));
        assert_eq!(at_1x.cell_width, px(7.697), "the advance is kept as measured");

        let at_150 = CellMetrics::from_font(px(7.697), px(10.39), px(3.42), 1.5);
        assert_eq!(at_150.line_height, px(14.)); // 20.7 device pixels → 21 → 14.0
        let at_125 = CellMetrics::from_font(px(7.697), px(10.39), px(3.42), 1.25);
        assert_eq!(at_125.line_height, px(14.4)); // 17.26 device pixels → 18 → 14.4
        let at_2x = CellMetrics::from_font(px(7.697), px(10.39), px(3.42), 2.);
        assert_eq!(at_2x.line_height, px(14.)); // 27.6 device pixels → 28 → 14.0
    }

    #[test]
    fn a_whole_line_height_does_not_grow() {
        let metrics = CellMetrics::from_font(px(8.), px(12.), px(4.), 1.);
        assert_eq!(metrics.line_height, px(16.));
        assert_eq!(metrics.baseline, px(12.));
    }

    #[test]
    fn baseline_is_inside_the_row_on_a_device_pixel() {
        for scale in [1_f32, 1.25, 1.5, 2., 3.] {
            let metrics = CellMetrics::from_font(px(7.697), px(10.39), px(3.42), scale);
            let device = f32::from(metrics.baseline) * scale;
            assert!((device - device.round()).abs() < 1e-3, "baseline {device} at {scale}x");
            assert!(metrics.baseline > px(0.) && metrics.baseline < metrics.line_height);
            // The text is centred: the baseline is the ascent plus half the spare height.
            let spare = f32::from(metrics.line_height) - 13.81;
            assert!(
                (f32::from(metrics.baseline) - (10.39 + spare / 2.)).abs() <= 0.5 / scale + 1e-3
            );
        }
    }

    #[test]
    fn descent_sign_is_ignored() {
        let positive = CellMetrics::from_font(px(8.), px(11.2), px(3.1), 1.);
        let negative = CellMetrics::from_font(px(8.), px(11.2), px(-3.1), 1.);
        assert_eq!(positive, negative);
    }

    #[test]
    fn degenerate_fonts_still_give_a_usable_cell() {
        let metrics = CellMetrics::from_font(px(0.), px(0.), px(0.), 0.);
        assert!(metrics.cell_width >= px(1.));
        assert!(metrics.line_height >= px(1.));
    }

    #[test]
    fn pick_family_takes_the_first_installed_candidate() {
        let installed = ["Arial".to_owned(), "Consolas".to_owned(), "Cascadia Mono".to_owned()];
        assert_eq!(pick_family(&["Cascadia Mono", "Consolas"], &installed), "Cascadia Mono");
        assert_eq!(pick_family(&["Cascadia Mono", "Consolas"], &installed[..2]), "Consolas");
        // Nothing installed (or the platform lists no fonts): the last, always-shipped one.
        assert_eq!(pick_family(&["Cascadia Mono", "Consolas"], &[]), "Consolas");
        assert_eq!(pick_family(&["SF Mono", "Menlo"], &installed), "Menlo");
        assert_eq!(pick_family(&[], &installed), "monospace");
    }

    #[test]
    fn default_families_ship_with_the_platform() {
        #[cfg(target_os = "windows")]
        {
            assert_eq!(DEFAULT_FONT_FAMILIES, ["Cascadia Mono", "Consolas"]);
            assert_eq!(DEFAULT_EMOJI_FAMILY, "Segoe UI Emoji");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(DEFAULT_FONT_FAMILIES, ["SF Mono", "Menlo"]);
            assert_eq!(DEFAULT_EMOJI_FAMILY, "Apple Color Emoji");
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            assert_eq!(DEFAULT_FONT_FAMILIES.last(), Some(&"DejaVu Sans Mono"));
            assert!(
                !DEFAULT_FONT_FAMILIES.contains(&"monospace"),
                "an alias names no font in GPUI"
            );
            assert_eq!(DEFAULT_EMOJI_FAMILY, "Noto Color Emoji");
        }
    }

    #[test]
    fn terminal_font_has_ligatures_off_and_an_emoji_fallback() {
        let font = terminal_font("Consolas");
        assert_eq!(font.family.as_ref(), "Consolas");
        assert_eq!(font.features.is_calt_enabled(), Some(false));
        assert!(font.features.tag_value_list().contains(&("liga".to_owned(), 0)));
        let fallbacks = font.fallbacks.expect("an emoji fallback");
        assert_eq!(fallbacks.fallback_list(), [DEFAULT_EMOJI_FAMILY.to_owned()]);
        assert_eq!(font.weight, FontWeight::NORMAL);
        assert_eq!(font.style, FontStyle::Normal);
    }
}
