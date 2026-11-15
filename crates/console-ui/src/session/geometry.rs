//! The arithmetic of a frame, without GPUI state: layout units, where the parts of a block
//! are, and when a pane size counts as settled (spec §5.6, §7.2).
//!
//! # Units
//!
//! The document model counts heights in integer layout units. Here one unit is one **device
//! pixel**: the row height of the terminal font is a whole number of device pixels
//! ([`CellMetrics`](crate::terminal::CellMetrics)), so rows tile exactly at every scale
//! factor, and a position is converted to `f32` pixels only relative to the pane, where it
//! is small.

use std::ops::Range;

use gpui::{Pixels, px};

/// Converts between logical pixels and layout units at one scale factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Units {
    scale: f32,
}

impl Units {
    /// Units at `scale_factor` device pixels per logical pixel. A scale that is not a
    /// positive number counts as 1.
    #[must_use]
    pub fn new(scale_factor: f32) -> Self {
        Self {
            scale: if scale_factor.is_finite() && scale_factor > 0. { scale_factor } else { 1. },
        }
    }

    /// The nearest whole number of units, never negative. For lengths that are whole device
    /// pixels already, such as the row height.
    #[must_use]
    pub fn round(self, length: Pixels) -> u64 {
        // The cast saturates and maps NaN to zero.
        (f32::from(length) * self.scale).round().max(0.) as u64
    }

    /// The whole units that cover `length`. The small tolerance keeps a length that is whole
    /// already (20.000002) from growing by a unit.
    #[must_use]
    pub fn ceil(self, length: Pixels) -> u64 {
        (f32::from(length) * self.scale - 0.01).ceil().max(0.) as u64
    }

    /// The whole units inside `length`.
    #[must_use]
    pub fn floor(self, length: Pixels) -> u64 {
        (f32::from(length) * self.scale + 0.01).floor().max(0.) as u64
    }

    /// A position relative to the pane, in logical pixels.
    #[must_use]
    pub fn to_px(self, units: i64) -> Pixels {
        px(units as f32 / self.scale)
    }

    /// A user scroll of `delta` logical pixels as units for the model: GPUI reports a
    /// positive `y` when the content moves down, which is a scroll **up** (negative) there.
    #[must_use]
    pub fn scroll(self, delta_y: Pixels) -> i64 {
        // The cast saturates and maps NaN to zero.
        -((f32::from(delta_y) * self.scale).round() as i64)
    }
}

/// The heights a frame lays blocks out with, in layout units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// One row of the terminal grid.
    pub row: u64,
    /// The box of the collapsed-rows notice; at least one row.
    pub notice: u64,
}

/// How the rows of one block are shown: all of them, or a head and a tail preview around a
/// notice (spec §4.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    /// Rows of the block at the pane's width.
    pub row_count: u64,
    /// The rows hidden between the previews, when the block is shown collapsed.
    pub hidden: Option<Range<u64>>,
}

impl Shape {
    /// Rows of the head preview, or every row of a block that is not collapsed.
    #[must_use]
    pub fn head_rows(&self) -> u64 {
        self.hidden.as_ref().map_or(self.row_count, |hidden| hidden.start.min(self.row_count))
    }

    /// Rows of the tail preview; zero for a block that is not collapsed.
    #[must_use]
    pub fn tail_rows(&self) -> u64 {
        self.hidden.as_ref().map_or(0, |hidden| self.row_count.saturating_sub(hidden.end))
    }

    /// The rows of height the document model gives the block: every shown row, and one row
    /// for the hidden ones.
    #[must_use]
    pub fn model_rows(&self) -> u64 {
        match &self.hidden {
            None => self.row_count,
            Some(_) => self.head_rows().saturating_add(1).saturating_add(self.tail_rows()),
        }
    }

    /// What the notice adds to the one row the model gives it.
    fn notice_extra(&self, parts: Parts) -> u64 {
        if self.hidden.is_some() { parts.notice.saturating_sub(parts.row) } else { 0 }
    }

    /// The height of the block with a header of `header` units.
    #[must_use]
    pub fn height(&self, header: u64, parts: Parts) -> u64 {
        self.model_rows()
            .saturating_mul(parts.row)
            .saturating_add(header)
            .saturating_add(self.notice_extra(parts))
    }

    /// The header height that a block of `height` units has in the model's geometry: what is
    /// left of the height after the rows and the notice. Zero for a block that was never
    /// laid out.
    #[must_use]
    pub fn header_in(&self, height: u64, parts: Parts) -> u64 {
        height
            .saturating_sub(self.model_rows().saturating_mul(parts.row))
            .saturating_sub(self.notice_extra(parts))
    }

    /// Offset of head row `row` from the block's top edge.
    #[must_use]
    pub fn head_row_top(&self, header: u64, parts: Parts, row: u64) -> u64 {
        header.saturating_add(row.saturating_mul(parts.row))
    }

    /// Offset of the notice from the block's top edge.
    #[must_use]
    pub fn notice_top(&self, header: u64, parts: Parts) -> u64 {
        self.head_row_top(header, parts, self.head_rows())
    }

    /// Offset of tail row `row` (a row number of the block) from the block's top edge.
    #[must_use]
    pub fn tail_row_top(&self, header: u64, parts: Parts, row: u64) -> u64 {
        let first_tail = self.hidden.as_ref().map_or(self.row_count, |hidden| hidden.end);
        self.notice_top(header, parts)
            .saturating_add(parts.notice)
            .saturating_add(row.saturating_sub(first_tail).saturating_mul(parts.row))
    }
}

/// True when `top .. top + height` (relative to the pane's top edge) shows inside a pane of
/// `viewport` units. A part of no height shows nowhere.
#[must_use]
pub fn shows(top: i64, height: u64, viewport: u64) -> bool {
    let bottom = top.saturating_add(i64::try_from(height).unwrap_or(i64::MAX));
    height > 0 && bottom > 0 && top < i64::try_from(viewport).unwrap_or(i64::MAX)
}

/// `a - b` as a signed offset, saturating.
#[must_use]
pub fn offset(a: u64, b: u64) -> i64 {
    if a >= b {
        i64::try_from(a - b).unwrap_or(i64::MAX)
    } else {
        i64::try_from(b - a).map_or(i64::MIN, |difference| -difference)
    }
}

/// The rows of the active block that are the program's live screen in the block list (spec
/// §5.7), given the block row of the screen's first row as the daemon knows it: `first ..`
/// the block's end, at most `screen_rows` of them. `None` when that is no row, or when the
/// facts disagree (the cursor is not on the screen).
///
/// The daemon keeps an active block as its history followed by the live screen, so the
/// screen is the block's last rows. How many, the view cannot tell: the engine counts the
/// screen's rows only down to its last non-blank row below the cursor, so blank rows at the
/// bottom of a scrolled screen (after a clear, an erase below the cursor, a menu that closed)
/// and history rows of a block shorter than the screen look the same as screen rows. An
/// estimate would report rows the program did not draw; the first row comes from the daemon
/// (`Cursor.screen_first_row`, contract C-1.6; STATUS F-63). While a resize is under way the
/// PTY and the pane can differ in height: a cursor that is not within `screen_rows` of the
/// first row gives `None`, and the mouse reports nothing until the two agree again.
#[must_use]
pub fn live_screen(
    row_count: u64,
    first: u64,
    cursor_row: u64,
    screen_rows: u16,
) -> Option<Range<u64>> {
    let end = row_count.min(first.saturating_add(u64::from(screen_rows)));
    (first < end && (first..end).contains(&cursor_row)).then_some(first..end)
}

/// What a frame does about the size it sees ([`SizeSettle::observe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeStep {
    /// The pane is hidden or smaller than one cell: nothing is laid out and nothing is sent.
    Hidden,
    /// The size was seen for the first time: it is not used yet, and one more frame is
    /// wanted to confirm it.
    Settling,
    /// The size stands. `changed` is true in the one frame in which it became the settled
    /// size: that frame applies it to the model and sends the resize.
    Settled {
        /// True once per settled size.
        changed: bool,
    },
}

/// Decides when a pane size is used (spec §5.5 item 6; brief: "ONE `Resize` after the layout
/// settles, debounced by frames, not by a timer").
///
/// **Rule: a size is settled when two consecutive frames compute it.** A frame that sees a
/// new size asks for exactly one more frame and changes nothing; if that frame sees the same
/// size, the size is applied: the model gets the new width and the daemon one `Resize`.
/// While a window is being dragged every frame sees another size, so nothing is sent and no
/// row is fetched for a width that is gone a frame later. A size equal to the settled one
/// needs no confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeSettle<T> {
    candidate: Option<T>,
    settled: Option<T>,
}

impl<T> Default for SizeSettle<T> {
    fn default() -> Self {
        Self { candidate: None, settled: None }
    }
}

impl<T: Copy + PartialEq> SizeSettle<T> {
    /// The size in use, once one has settled.
    #[cfg(test)]
    fn settled(&self) -> Option<T> {
        self.settled
    }

    /// Takes the size a frame computed; `None` for a hidden or zero-size pane.
    pub fn observe(&mut self, seen: Option<T>) -> SizeStep {
        let Some(seen) = seen else {
            self.candidate = None;
            return SizeStep::Hidden;
        };
        if self.settled == Some(seen) {
            self.candidate = Some(seen);
            return SizeStep::Settled { changed: false };
        }
        if self.candidate == Some(seen) {
            self.settled = Some(seen);
            return SizeStep::Settled { changed: true };
        }
        self.candidate = Some(seen);
        SizeStep::Settling
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARTS: Parts = Parts { row: 20, notice: 30 };

    fn full(rows: u64) -> Shape {
        Shape { row_count: rows, hidden: None }
    }

    fn collapsed(rows: u64, hidden: Range<u64>) -> Shape {
        Shape { row_count: rows, hidden: Some(hidden) }
    }

    #[test]
    fn the_live_screen_starts_where_the_daemon_says() {
        // A fresh screen; a full one; one cleared inside the block (blank rows below the
        // cursor are not in the block); a block shorter than the screen with history.
        assert_eq!(live_screen(3, 0, 2, 24), Some(0..3));
        assert_eq!(live_screen(1000, 976, 999, 24), Some(976..1000));
        assert_eq!(live_screen(1000, 998, 998, 24), Some(998..1000));
        assert_eq!(live_screen(5, 3, 4, 24), Some(3..5));
        // Never taller than the screen.
        assert_eq!(live_screen(1000, 10, 20, 24), Some(10..34));
        // Facts that disagree: no screen, so no report.
        assert_eq!(live_screen(1000, 976, 975, 24), None, "the cursor above the screen");
        assert_eq!(live_screen(1000, 10, 40, 24), None, "the cursor below the screen");
        assert_eq!(live_screen(5, 5, 5, 24), None, "a first row past the block");
        assert_eq!(live_screen(0, 0, 0, 24), None);
        assert_eq!(live_screen(5, 0, 4, 0), None);
    }

    #[test]
    fn units_are_device_pixels() {
        let units = Units::new(1.5);
        assert_eq!(units.round(px(20.)), 30);
        assert_eq!(units.ceil(px(20.1)), 31);
        assert_eq!(units.ceil(px(20.)), 30, "a whole length does not grow");
        assert_eq!(units.floor(px(20.9)), 31);
        assert_eq!(units.to_px(30), px(20.));
        assert_eq!(units.to_px(-45), px(-30.));
        // Negative and non-numeric lengths are nothing.
        assert_eq!(units.round(px(-5.)), 0);
        assert_eq!(units.ceil(px(f32::NAN)), 0);
        // A broken scale factor counts as 1.
        for scale in [0., -2., f32::NAN, f32::INFINITY] {
            assert_eq!(Units::new(scale).round(px(7.)), 7);
        }
    }

    #[test]
    fn a_wheel_turn_towards_the_user_scrolls_up() {
        let units = Units::new(2.);
        // GPUI: positive y moves the content down, towards older output.
        assert_eq!(units.scroll(px(30.)), -60);
        assert_eq!(units.scroll(px(-30.)), 60);
        assert_eq!(units.scroll(px(0.)), 0);
        assert_eq!(units.scroll(px(f32::NAN)), 0);
    }

    #[test]
    fn a_full_block_is_its_header_and_its_rows() {
        let shape = full(7);
        assert_eq!((shape.head_rows(), shape.tail_rows(), shape.model_rows()), (7, 0, 7));
        assert_eq!(shape.height(45, PARTS), 45 + 7 * 20);
        assert_eq!(shape.header_in(45 + 7 * 20, PARTS), 45);
        assert_eq!(shape.head_row_top(45, PARTS, 0), 45);
        assert_eq!(shape.head_row_top(45, PARTS, 6), 45 + 120);
        // A block the model has not been told a header for.
        assert_eq!(shape.header_in(7 * 20, PARTS), 0);
        assert_eq!(shape.header_in(0, PARTS), 0, "an estimate below the rows");
    }

    #[test]
    fn a_collapsed_block_is_head_notice_and_tail() {
        // 1,000 rows: 5 at the head, 5 at the tail, 990 hidden.
        let shape = collapsed(1000, 5..995);
        assert_eq!((shape.head_rows(), shape.tail_rows(), shape.model_rows()), (5, 5, 11));
        // The model gives the notice one row; the box is ten units taller.
        assert_eq!(shape.height(45, PARTS), 45 + 5 * 20 + 30 + 5 * 20);
        assert_eq!(shape.header_in(shape.height(45, PARTS), PARTS), 45);
        assert_eq!(shape.notice_top(45, PARTS), 45 + 100);
        assert_eq!(shape.tail_row_top(45, PARTS, 995), 45 + 100 + 30);
        assert_eq!(shape.tail_row_top(45, PARTS, 999), 45 + 100 + 30 + 80);
        // No head, or no tail.
        let headless = collapsed(100, 0..95);
        assert_eq!((headless.head_rows(), headless.tail_rows()), (0, 5));
        assert_eq!(headless.notice_top(0, PARTS), 0);
        let tailless = collapsed(100, 5..100);
        assert_eq!((tailless.head_rows(), tailless.tail_rows()), (5, 0));
    }

    #[test]
    fn a_shape_that_contradicts_itself_does_not_overflow() {
        // Hidden rows beyond the row count, and counts at the edge of the range.
        let shape = collapsed(3, 10..u64::MAX);
        assert_eq!((shape.head_rows(), shape.tail_rows()), (3, 0));
        let huge = full(u64::MAX);
        assert_eq!(huge.height(u64::MAX, PARTS), u64::MAX);
        assert_eq!(huge.head_row_top(5, PARTS, u64::MAX), u64::MAX);
        assert_eq!(collapsed(u64::MAX, 1..2).tail_row_top(u64::MAX, PARTS, u64::MAX), u64::MAX);
    }

    #[test]
    fn a_part_shows_when_it_overlaps_the_pane() {
        assert!(shows(0, 10, 100));
        assert!(shows(-9, 10, 100), "one unit is inside");
        assert!(!shows(-10, 10, 100), "it ends at the top edge");
        assert!(shows(99, 10, 100));
        assert!(!shows(100, 10, 100), "it starts at the bottom edge");
        assert!(!shows(50, 0, 100), "nothing to show");
        assert!(!shows(0, 10, 0), "no pane");
        // The far ends of the range neither overflow nor show.
        assert!(!shows(i64::MAX, u64::MAX, 100));
        assert!(!shows(i64::MIN, 5, 100));
    }

    #[test]
    fn offsets_are_signed_and_saturate() {
        assert_eq!(offset(10, 4), 6);
        assert_eq!(offset(4, 10), -6);
        assert_eq!(offset(u64::MAX, 0), i64::MAX);
        assert_eq!(offset(0, u64::MAX), i64::MIN);
    }

    #[test]
    fn a_size_settles_when_two_frames_in_a_row_see_it() {
        let mut settle = SizeSettle::default();
        assert_eq!(settle.settled(), None);
        assert_eq!(settle.observe(Some((80, 24))), SizeStep::Settling);
        assert_eq!(settle.settled(), None, "one frame is not enough");
        assert_eq!(settle.observe(Some((80, 24))), SizeStep::Settled { changed: true });
        assert_eq!(settle.settled(), Some((80, 24)));
        // Every later frame of that size changes nothing.
        for _ in 0..3 {
            assert_eq!(settle.observe(Some((80, 24))), SizeStep::Settled { changed: false });
        }
    }

    #[test]
    fn a_drag_through_many_sizes_settles_once_at_the_end() {
        let mut settle = SizeSettle::default();
        settle.observe(Some(80));
        settle.observe(Some(80));
        let mut changes = 0;
        for cols in [81, 85, 90, 97, 100, 100, 100] {
            match settle.observe(Some(cols)) {
                SizeStep::Settled { changed: true } => {
                    changes += 1;
                    assert_eq!(cols, 100);
                }
                SizeStep::Settling => assert_eq!(settle.settled(), Some(80), "still the old size"),
                SizeStep::Settled { changed: false } => assert_eq!(cols, 100),
                SizeStep::Hidden => unreachable!("the pane is visible"),
            }
        }
        assert_eq!(changes, 1);
        assert_eq!(settle.settled(), Some(100));
    }

    #[test]
    fn going_back_to_the_settled_size_needs_no_second_frame() {
        let mut settle = SizeSettle::default();
        settle.observe(Some(80));
        settle.observe(Some(80));
        assert_eq!(settle.observe(Some(81)), SizeStep::Settling);
        assert_eq!(settle.observe(Some(80)), SizeStep::Settled { changed: false });
        // And the abandoned size starts over.
        assert_eq!(settle.observe(Some(81)), SizeStep::Settling);
        assert_eq!(settle.observe(Some(81)), SizeStep::Settled { changed: true });
    }

    #[test]
    fn a_hidden_pane_settles_nothing_and_keeps_the_last_size() {
        let mut settle = SizeSettle::default();
        assert_eq!(settle.observe(None), SizeStep::Hidden);
        settle.observe(Some(80));
        // Hidden between the two frames: the size was not confirmed.
        assert_eq!(settle.observe(None), SizeStep::Hidden);
        assert_eq!(settle.observe(Some(80)), SizeStep::Settling);
        assert_eq!(settle.observe(Some(80)), SizeStep::Settled { changed: true });
        // Hidden and shown again at the same size: nothing to do.
        assert_eq!(settle.observe(None), SizeStep::Hidden);
        assert_eq!(settle.settled(), Some(80));
        assert_eq!(settle.observe(Some(80)), SizeStep::Settled { changed: false });
    }
}
