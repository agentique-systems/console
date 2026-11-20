//! Mouse input for a live cell (spec §4.6, §5.5), without GPUI's event plumbing: which events
//! go to the program, in which cells.
//!
//! A press goes to the program only while it asked for mouse reports, the pointer is over a
//! cell, and Shift is not held (Shift keeps the mouse for selection, as terminals do). The
//! program then gets that button's drag and release wherever the pointer goes, and nothing of a
//! press it did not get. Encoding is the session host's (§5.5); the client only decides
//! routing and cells.

use console_domain::input::{InputEvent, Modifiers, MouseAction, MouseButton, MouseEvent};
use console_domain::screen::MouseTracking;
use gpui::{Pixels, Point, Size, point, px, size};

/// Most wheel reports sent for one scroll event *(tunable)*: a touchpad fling can report many
/// lines at once.
const MAX_WHEEL_STEPS: u32 = 32;

/// Where the program's screen is inside the live cell's element, and its cells (spec §3.5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridGeometry {
    /// Top-left corner of cell (0, 0), relative to the element's top-left corner.
    pub origin: Point<Pixels>,
    /// Size of one cell.
    pub cell: Size<Pixels>,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

impl Default for GridGeometry {
    /// An 80 × 24 screen of 8 × 16 pixel cells at the element's corner.
    fn default() -> Self {
        Self { origin: point(px(0.), px(0.)), cell: size(px(8.), px(16.)), cols: 80, rows: 24 }
    }
}

impl GridGeometry {
    /// The cell under `p` (relative to the element), or `None` outside the screen.
    #[must_use]
    pub fn cell_at(&self, p: Point<Pixels>) -> Option<(u16, u16)> {
        let (col, row) = self.fractional(p)?;
        let inside =
            col >= 0. && row >= 0. && col < f32::from(self.cols) && row < f32::from(self.rows);
        inside.then(|| (clamp(col, self.cols), clamp(row, self.rows)))
    }

    /// The cell nearest to `p`, also outside the screen (a drag that left it).
    #[must_use]
    pub fn nearest_cell(&self, p: Point<Pixels>) -> Option<(u16, u16)> {
        let (col, row) = self.fractional(p)?;
        Some((clamp(col, self.cols), clamp(row, self.rows)))
    }

    /// The top-left corner of a cell, relative to the element.
    #[must_use]
    pub fn cell_origin(&self, (col, row): (u16, u16)) -> Point<Pixels> {
        self.origin + point(self.cell.width * f32::from(col), self.cell.height * f32::from(row))
    }

    fn fractional(&self, p: Point<Pixels>) -> Option<(f32, f32)> {
        let (width, height) = (self.cell.width.as_f32(), self.cell.height.as_f32());
        if self.cols == 0 || self.rows == 0 || !(width > 0. && height > 0.) {
            return None;
        }
        let col = ((p.x - self.origin.x).as_f32() / width).floor();
        let row = ((p.y - self.origin.y).as_f32() / height).floor();
        (col.is_finite() && row.is_finite()).then_some((col, row))
    }
}

/// `index` clamped into `0..count` (`count >= 1`).
fn clamp(index: f32, count: u16) -> u16 {
    // Clamped to 0..=count - 1 first, so the cast neither truncates nor wraps.
    index.clamp(0., f32::from(count - 1)) as u16
}

/// The mouse state of one live cell.
#[derive(Debug, Default)]
pub(crate) struct MouseState {
    /// Buttons whose press the program got, in press order.
    claimed: Vec<MouseButton>,
    /// The cell of the last report.
    last: Option<(u16, u16)>,
    /// Scrolled lines not yet reported.
    wheel: f32,
}

impl MouseState {
    /// A button went down over `cell` (`None`: not over the screen). True when the program
    /// gets it (the owner must not start a selection).
    pub(crate) fn press(
        &mut self,
        tracking: MouseTracking,
        shift: bool,
        button: MouseButton,
        cell: Option<(u16, u16)>,
        modifiers: Modifiers,
        out: &mut Vec<InputEvent>,
    ) -> bool {
        let Some((col, row)) = cell else {
            return false;
        };
        if tracking == MouseTracking::Off || shift {
            return false;
        }
        if !self.claimed.contains(&button) {
            self.claimed.push(button);
        }
        self.last = Some((col, row));
        out.push(mouse(MouseAction::Press, Some(button), (col, row), modifiers));
        true
    }

    /// A button went up at `cell` (the nearest cell). True when it was the program's.
    pub(crate) fn release(
        &mut self,
        tracking: MouseTracking,
        button: MouseButton,
        cell: Option<(u16, u16)>,
        modifiers: Modifiers,
        out: &mut Vec<InputEvent>,
    ) -> bool {
        let Some(index) = self.claimed.iter().position(|claimed| *claimed == button) else {
            return false;
        };
        self.claimed.remove(index);
        let at = cell.or(self.last).unwrap_or((0, 0));
        // X10 reports presses only.
        if !matches!(tracking, MouseTracking::Off | MouseTracking::Press) {
            out.push(mouse(MouseAction::Release, Some(button), at, modifiers));
        }
        true
    }

    /// The pointer moved to `cell` (the nearest cell while a claimed button is held, else the
    /// cell under it). Reported once per cell, while the program asked for motion.
    pub(crate) fn moved(
        &mut self,
        tracking: MouseTracking,
        cell: Option<(u16, u16)>,
        modifiers: Modifiers,
        out: &mut Vec<InputEvent>,
    ) -> bool {
        let held = self.claimed.first().copied();
        let wanted = match tracking {
            MouseTracking::Drag => held.is_some(),
            MouseTracking::Motion => true,
            MouseTracking::Off | MouseTracking::Press | MouseTracking::PressRelease => false,
        };
        let Some(cell) = cell else {
            return false;
        };
        if !wanted || self.last == Some(cell) {
            return wanted;
        }
        self.last = Some(cell);
        out.push(mouse(MouseAction::Move, held, cell, modifiers));
        true
    }

    /// The wheel turned by `lines` (positive: up) over `cell`. `to_program`: the wheel is the
    /// program's (it asked for mouse reports, or shows the alternate screen, where the session
    /// host applies alternate scroll, and Shift is up). True when the program gets it (the
    /// owner must not scroll).
    pub(crate) fn wheel(
        &mut self,
        to_program: bool,
        lines: f32,
        cell: Option<(u16, u16)>,
        modifiers: Modifiers,
        out: &mut Vec<InputEvent>,
    ) -> bool {
        let Some(cell) = cell else {
            return false;
        };
        if !to_program || !lines.is_finite() {
            return false;
        }
        self.wheel += lines;
        let steps = self.wheel.trunc();
        self.wheel -= steps;
        let button = if steps > 0. { MouseButton::WheelUp } else { MouseButton::WheelDown };
        let count = (steps.abs() as u32).min(MAX_WHEEL_STEPS);
        for _ in 0..count {
            out.push(mouse(MouseAction::Press, Some(button), cell, modifiers));
        }
        true
    }

    /// The live cell lost the focus: the program gets the release of every button it holds.
    pub(crate) fn focus_lost(&mut self, tracking: MouseTracking, out: &mut Vec<InputEvent>) {
        let at = self.last.unwrap_or((0, 0));
        for button in self.claimed.drain(..) {
            if !matches!(tracking, MouseTracking::Off | MouseTracking::Press) {
                out.push(mouse(MouseAction::Release, Some(button), at, Modifiers::empty()));
            }
        }
        self.wheel = 0.;
    }
}

fn mouse(
    action: MouseAction,
    button: Option<MouseButton>,
    (col, row): (u16, u16),
    modifiers: Modifiers,
) -> InputEvent {
    InputEvent::Mouse(MouseEvent { action, button, col, row, modifiers })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> GridGeometry {
        GridGeometry {
            origin: point(px(10.), px(20.)),
            cell: size(px(8.), px(16.)),
            cols: 80,
            rows: 24,
        }
    }

    #[test]
    fn cells_are_found_inside_and_nearest_outside() {
        let grid = grid();
        assert_eq!(grid.cell_at(point(px(10.), px(20.))), Some((0, 0)));
        assert_eq!(grid.cell_at(point(px(17.9), px(35.9))), Some((0, 0)));
        assert_eq!(grid.cell_at(point(px(18.), px(36.))), Some((1, 1)));
        assert_eq!(grid.cell_at(point(px(9.), px(20.))), None);
        assert_eq!(grid.cell_at(point(px(10. + 640.), px(20.))), None);
        assert_eq!(grid.nearest_cell(point(px(-50.), px(9000.))), Some((0, 23)));
        assert_eq!(grid.cell_origin((2, 1)), point(px(26.), px(36.)));
        let empty = GridGeometry { cols: 0, ..grid };
        assert_eq!(empty.cell_at(point(px(10.), px(20.))), None);
    }

    #[test]
    fn presses_go_to_the_program_only_when_it_asked_and_shift_is_up() {
        let mut state = MouseState::default();
        let mut out = Vec::new();
        let m = Modifiers::empty();
        assert!(!state.press(
            MouseTracking::Off,
            false,
            MouseButton::Left,
            Some((1, 1)),
            m,
            &mut out
        ));
        assert!(!state.press(
            MouseTracking::PressRelease,
            true,
            MouseButton::Left,
            Some((1, 1)),
            m,
            &mut out
        ));
        assert!(!state.press(
            MouseTracking::PressRelease,
            false,
            MouseButton::Left,
            None,
            m,
            &mut out
        ));
        assert!(out.is_empty());
        // A release of a press the program never got is the owner's.
        assert!(!state.release(
            MouseTracking::PressRelease,
            MouseButton::Left,
            Some((1, 1)),
            m,
            &mut out
        ));
        assert!(state.press(
            MouseTracking::PressRelease,
            false,
            MouseButton::Left,
            Some((3, 4)),
            m,
            &mut out
        ));
        assert!(state.release(MouseTracking::PressRelease, MouseButton::Left, None, m, &mut out));
        assert_eq!(
            out,
            vec![
                mouse(MouseAction::Press, Some(MouseButton::Left), (3, 4), m),
                mouse(MouseAction::Release, Some(MouseButton::Left), (3, 4), m),
            ]
        );
        for event in &out {
            assert_eq!(event.validate(), Ok(()));
        }
    }

    #[test]
    fn motion_follows_the_mode_and_is_reported_once_per_cell() {
        let mut state = MouseState::default();
        let mut out = Vec::new();
        let m = Modifiers::empty();
        assert!(!state.moved(MouseTracking::Drag, Some((1, 1)), m, &mut out));
        state.press(MouseTracking::Drag, false, MouseButton::Left, Some((1, 1)), m, &mut out);
        assert!(state.moved(MouseTracking::Drag, Some((1, 1)), m, &mut out));
        assert!(state.moved(MouseTracking::Drag, Some((2, 1)), m, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(out[1], mouse(MouseAction::Move, Some(MouseButton::Left), (2, 1), m));
        let mut any = MouseState::default();
        let mut out = Vec::new();
        assert!(any.moved(MouseTracking::Motion, Some((5, 5)), m, &mut out));
        assert_eq!(out, vec![mouse(MouseAction::Move, None, (5, 5), m)]);
    }

    #[test]
    fn the_wheel_reports_whole_lines_and_is_bounded() {
        let mut state = MouseState::default();
        let mut out = Vec::new();
        let m = Modifiers::empty();
        assert!(state.wheel(true, 0.5, Some((0, 0)), m, &mut out));
        assert!(out.is_empty());
        state.wheel(true, 0.6, Some((0, 0)), m, &mut out);
        assert_eq!(out, vec![mouse(MouseAction::Press, Some(MouseButton::WheelUp), (0, 0), m)]);
        out.clear();
        state.wheel(true, -1000., Some((0, 0)), m, &mut out);
        assert_eq!(out.len(), MAX_WHEEL_STEPS as usize);
        assert!(!state.wheel(false, 3., Some((0, 0)), m, &mut out));
    }

    #[test]
    fn losing_the_focus_releases_the_programs_buttons() {
        let mut state = MouseState::default();
        let mut out = Vec::new();
        let m = Modifiers::empty();
        state.press(MouseTracking::Drag, false, MouseButton::Right, Some((7, 2)), m, &mut out);
        out.clear();
        state.focus_lost(MouseTracking::Drag, &mut out);
        assert_eq!(out, vec![mouse(MouseAction::Release, Some(MouseButton::Right), (7, 2), m)]);
        assert!(!state.release(MouseTracking::Drag, MouseButton::Right, None, m, &mut out));
    }
}
