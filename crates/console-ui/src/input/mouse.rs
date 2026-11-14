//! Pixels to cells, and GPUI mouse events to `console_input` mouse events (spec §5.7).

use console_input::{MouseButton, MouseEvent, MouseEventKind};
use gpui::{NavigationDirection, Pixels, Point, ScrollDelta, Size};

use super::keys::modifiers_from_gpui;

/// Most wheel reports sent for one scroll event. A touchpad fling can report hundreds of lines
/// at once; the application gains nothing from that many reports in one frame.
const MAX_WHEEL_STEPS: u16 = 32;

/// Where the cell grid is and how large its cells are, in window coordinates (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridGeometry {
    /// Top-left corner of cell (0, 0).
    pub origin: Point<Pixels>,
    /// Size of one cell.
    pub cell: Size<Pixels>,
    /// Number of columns.
    pub cols: u16,
    /// Number of rows.
    pub rows: u16,
}

impl GridGeometry {
    /// The cell under `position`; see [`cell_at`].
    #[must_use]
    pub fn cell_at(&self, position: Point<Pixels>) -> Option<(u16, u16)> {
        cell_at(position, self.origin, self.cell, self.cols, self.rows)
    }

    /// The cell nearest to `position`; see [`nearest_cell`].
    #[must_use]
    pub fn nearest_cell(&self, position: Point<Pixels>) -> Option<(u16, u16)> {
        nearest_cell(position, self.origin, self.cell, self.cols, self.rows)
    }
}

/// The zero-based `(column, row)` of the cell under `position`, or `None` when the position is
/// outside the grid or the grid has no cells (spec §5.7 mouse modes).
///
/// A position on the line between two cells belongs to the cell to its right and below, as a
/// pixel belongs to the cell that starts at it. The result is always inside
/// `0..cols` × `0..rows`, also when the division rounds up at the far edge of a grid whose cell
/// size is not a whole number of pixels (a fractional display scale).
#[must_use]
pub fn cell_at(
    position: Point<Pixels>,
    grid_origin: Point<Pixels>,
    cell: Size<Pixels>,
    cols: u16,
    rows: u16,
) -> Option<(u16, u16)> {
    let (column, row) = fractional_cell(position, grid_origin, cell, cols, rows)?;
    let inside = column >= 0. && row >= 0. && column < f32::from(cols) && row < f32::from(rows);
    inside.then(|| (clamp_index(column, cols), clamp_index(row, rows)))
}

/// Like [`cell_at`], but a position outside the grid gives the cell nearest to it. `None` only
/// when the grid has no cells.
///
/// Used while a button is held: the application that saw the press also gets the drag and the
/// release when the pointer has left the grid.
#[must_use]
pub fn nearest_cell(
    position: Point<Pixels>,
    grid_origin: Point<Pixels>,
    cell: Size<Pixels>,
    cols: u16,
    rows: u16,
) -> Option<(u16, u16)> {
    let (column, row) = fractional_cell(position, grid_origin, cell, cols, rows)?;
    Some((clamp_index(column, cols), clamp_index(row, rows)))
}

/// The position in cell units, or `None` when the grid has no cells or the numbers are not
/// finite.
fn fractional_cell(
    position: Point<Pixels>,
    grid_origin: Point<Pixels>,
    cell: Size<Pixels>,
    cols: u16,
    rows: u16,
) -> Option<(f32, f32)> {
    let (width, height) = (cell.width.as_f32(), cell.height.as_f32());
    // A NaN size is not a size: the comparison is false for it.
    let has_area = width > 0. && height > 0.;
    if cols == 0 || rows == 0 || !has_area {
        return None;
    }
    let column = ((position.x - grid_origin.x).as_f32() / width).floor();
    let row = ((position.y - grid_origin.y).as_f32() / height).floor();
    (column.is_finite() && row.is_finite()).then_some((column, row))
}

/// `index` clamped into `0..count`. `count` is at least 1.
fn clamp_index(index: f32, count: u16) -> u16 {
    // The value is clamped to `0..=count - 1` first, so the cast cannot truncate or wrap.
    index.clamp(0., f32::from(count - 1)) as u16
}

/// Builds the mouse event the encoder takes (spec §5.7).
///
/// `cell` is the zero-based `(column, row)` from [`cell_at`]. The protocol has no click count:
/// a double click is two presses and two releases. Super and the lock states are not part of a
/// mouse report and are dropped by the encoder.
#[must_use]
pub fn mouse_event_from_gpui(
    kind: MouseEventKind,
    button: Option<gpui::MouseButton>,
    cell: (u16, u16),
    modifiers: &gpui::Modifiers,
) -> MouseEvent {
    MouseEvent {
        kind,
        button: button.map(button_from_gpui),
        column: cell.0,
        row: cell.1,
        modifiers: modifiers_from_gpui(modifiers),
    }
}

/// The xterm button of a GPUI button.
#[must_use]
pub fn button_from_gpui(button: gpui::MouseButton) -> MouseButton {
    match button {
        gpui::MouseButton::Left => MouseButton::Left,
        gpui::MouseButton::Middle => MouseButton::Middle,
        gpui::MouseButton::Right => MouseButton::Right,
        gpui::MouseButton::Navigate(NavigationDirection::Back) => MouseButton::Back,
        gpui::MouseButton::Navigate(NavigationDirection::Forward) => MouseButton::Forward,
    }
}

/// Where the pointer is for one mouse event, and over what (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerAt {
    /// The pointer, in window coordinates.
    pub position: Point<Pixels>,
    /// The modifiers held.
    pub modifiers: gpui::Modifiers,
    /// True when the pointer is over the grid element and nothing covers it there.
    pub hovered: bool,
    /// The cell grid.
    pub grid: GridGeometry,
}

/// The buttons whose press was given to the application (spec §5.7).
///
/// A press and its release belong together: the application gets the drag and the release of
/// exactly the buttons whose press it got, and the owner gets everything of the others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClaimedButtons(u8);

impl ClaimedButtons {
    /// In report order: with several buttons held, a drag names the first.
    const ALL: [MouseButton; 5] = [
        MouseButton::Left,
        MouseButton::Middle,
        MouseButton::Right,
        MouseButton::Back,
        MouseButton::Forward,
    ];
    /// The buttons every GPUI backend names in `MouseMoveEvent::pressed_button`
    /// (`gpui_linux/src/linux/x11/event.rs:56-66` knows no others).
    const SEEN_IN_MOVES: [MouseButton; 3] =
        [MouseButton::Left, MouseButton::Middle, MouseButton::Right];

    fn bit(button: MouseButton) -> u8 {
        Self::ALL.iter().position(|b| *b == button).map_or(0, |index| 1 << index)
    }

    pub(crate) fn insert(&mut self, button: MouseButton) {
        self.0 |= Self::bit(button);
    }

    /// Removes `button`; true when it was claimed.
    pub(crate) fn remove(&mut self, button: MouseButton) -> bool {
        let was = self.0 & Self::bit(button) != 0;
        self.0 &= !Self::bit(button);
        was
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The claimed buttons, in report order.
    pub(crate) fn iter(self) -> impl Iterator<Item = MouseButton> {
        Self::ALL.into_iter().filter(move |button| self.0 & Self::bit(*button) != 0)
    }

    /// The claimed buttons that a move event without a pressed button proves released.
    pub(crate) fn seen_in_moves(self) -> impl Iterator<Item = MouseButton> {
        self.iter().filter(|button| Self::SEEN_IN_MOVES.contains(button))
    }
}

/// Scroll distance that has not yet added up to a whole line.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct WheelRemainder {
    lines_x: f32,
    lines_y: f32,
}

/// The wheel steps of one scroll event: a button and how many times to report it.
pub(crate) type WheelSteps = [(MouseButton, u16); 2];

impl WheelRemainder {
    /// Adds `delta` and returns the whole lines it completes, vertical first.
    ///
    /// GPUI's sign convention (`gpui_windows/src/events.rs:577-594` and `622-634`): a positive
    /// `y` is the wheel turned away from the user (wheel up), and a positive `x` scrolls left.
    /// A pixel delta (touchpads) is divided by the cell height.
    pub(crate) fn add(&mut self, delta: ScrollDelta, cell: Size<Pixels>) -> WheelSteps {
        let (x, y) = match delta {
            ScrollDelta::Lines(lines) => (lines.x, lines.y),
            ScrollDelta::Pixels(pixels) => {
                let height = cell.height.as_f32();
                if height > 0. {
                    (pixels.x.as_f32() / height, pixels.y.as_f32() / height)
                } else {
                    (0., 0.)
                }
            }
        };
        let vertical = take_whole_lines(&mut self.lines_y, y);
        let horizontal = take_whole_lines(&mut self.lines_x, x);
        [
            (if vertical.0 { MouseButton::WheelUp } else { MouseButton::WheelDown }, vertical.1),
            (
                if horizontal.0 { MouseButton::WheelLeft } else { MouseButton::WheelRight },
                horizontal.1,
            ),
        ]
    }

    /// Forgets the partial line, when the pointer leaves the grid or reporting stops.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Adds `delta` to `remainder` and removes the whole lines: `(positive, count)`.
fn take_whole_lines(remainder: &mut f32, delta: f32) -> (bool, u16) {
    if !delta.is_finite() {
        return (true, 0);
    }
    // A change of direction starts over: half a line up does not cancel a line down.
    if *remainder != 0. && (*remainder > 0.) != (delta > 0.) {
        *remainder = 0.;
    }
    let total = *remainder + delta;
    let whole = total.trunc();
    *remainder = total - whole;
    // Clamped to `0..=MAX_WHEEL_STEPS` first, so the cast cannot truncate.
    let count = whole.abs().min(f32::from(MAX_WHEEL_STEPS)) as u16;
    (whole > 0., count)
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size};

    use super::*;

    fn cell() -> Size<Pixels> {
        size(px(10.), px(20.))
    }

    #[test]
    fn a_wheel_notch_of_three_lines_is_three_steps_up() {
        let mut wheel = WheelRemainder::default();
        let steps = wheel.add(ScrollDelta::Lines(point(0., 3.)), cell());
        assert_eq!(steps, [(MouseButton::WheelUp, 3), (MouseButton::WheelRight, 0)]);
        let steps = wheel.add(ScrollDelta::Lines(point(0., -1.)), cell());
        assert_eq!(steps[0], (MouseButton::WheelDown, 1));
    }

    #[test]
    fn pixel_deltas_add_up_to_lines() {
        let mut wheel = WheelRemainder::default();
        // 8 px of a 20 px cell: no whole line yet.
        for _ in 0..2 {
            let steps = wheel.add(ScrollDelta::Pixels(point(px(0.), px(-8.))), cell());
            assert_eq!(steps[0].1, 0);
        }
        // 24 px in total: one line down, 4 px kept.
        let steps = wheel.add(ScrollDelta::Pixels(point(px(0.), px(-8.))), cell());
        assert_eq!(steps[0], (MouseButton::WheelDown, 1));
        wheel.reset();
        assert_eq!(wheel, WheelRemainder::default());
    }

    #[test]
    fn a_change_of_direction_drops_the_partial_line() {
        let mut wheel = WheelRemainder::default();
        assert_eq!(wheel.add(ScrollDelta::Lines(point(0., 0.9)), cell())[0].1, 0);
        // 0.9 up then 0.9 down: nothing, and no "0.0 lines" either way.
        assert_eq!(wheel.add(ScrollDelta::Lines(point(0., -0.9)), cell())[0].1, 0);
        assert_eq!(
            wheel.add(ScrollDelta::Lines(point(0., -0.2)), cell())[0],
            (MouseButton::WheelDown, 1)
        );
    }

    #[test]
    fn horizontal_scrolling_and_limits() {
        let mut wheel = WheelRemainder::default();
        let steps = wheel.add(ScrollDelta::Lines(point(2., 0.)), cell());
        assert_eq!(steps[1], (MouseButton::WheelLeft, 2));
        let steps = wheel.add(ScrollDelta::Lines(point(-1., 0.)), cell());
        assert_eq!(steps[1], (MouseButton::WheelRight, 1));
        let steps = wheel.add(ScrollDelta::Lines(point(0., 10_000.)), cell());
        assert_eq!(steps[0], (MouseButton::WheelUp, MAX_WHEEL_STEPS));
        let steps = wheel.add(ScrollDelta::Lines(point(f32::NAN, f32::INFINITY)), cell());
        assert_eq!((steps[0].1, steps[1].1), (0, 0));
        let steps = wheel.add(ScrollDelta::Pixels(point(px(5.), px(5.))), size(px(0.), px(0.)));
        assert_eq!((steps[0].1, steps[1].1), (0, 0));
    }
}
