//! Live screens: the mutable, latest-wins view of a running run's terminal (spec §3.5, §5.3,
//! §5.4, §7.4 kind 3).
//!
//! A client that shows a live run subscribes to its screen and receives a [`ScreenUpdate`] with
//! `reset` set (the whole screen), then updates that carry only changed rows. A slow client gets
//! coalesced updates (spec §6.5). An update never lays text out for a client: rows are at the
//! terminal's width, which is the kernel session's one size (spec §7.6).

use crate::env::{EnvPath, PathError};
use crate::ids::RunId;
use crate::kernel::TerminalSize;
use crate::limits::{MAX_TITLE_CHARS, has_control_chars};
use crate::output::StyledText;

/// Cursor shape (DECSCUSR).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CursorShape {
    /// A block.
    #[default]
    Block,
    /// An underline.
    Underline,
    /// A vertical bar.
    Bar,
}

/// The cursor of a live screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Cursor {
    /// Column, from 0; less than the screen width.
    pub col: u16,
    /// Row, from 0; less than the screen height.
    pub row: u16,
    /// Shown (DECTCEM).
    pub visible: bool,
    /// Shape.
    pub shape: CursorShape,
    /// Blinking.
    pub blinking: bool,
}

/// Which mouse events the program asked for (spec §5.5); a client uses it to decide whether a
/// click selects text or goes to the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MouseTracking {
    /// None: mouse actions are the client's own (selection).
    #[default]
    Off,
    /// Button presses only (X10, mode 9).
    Press,
    /// Presses and releases (mode 1000).
    PressRelease,
    /// Also motion while a button is held (mode 1002).
    Drag,
    /// Also all motion (mode 1003).
    Motion,
}

/// The terminal modes a client needs to render a live screen and to route input to it
/// (spec §7.4 "the modes needed for rendering"). Encoding input is the session host's job; a
/// client never needs the modes for that (spec §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScreenModes {
    /// Reverse video (DECSCNM).
    pub reverse_video: bool,
    /// Mouse reporting.
    pub mouse: MouseTracking,
    /// Bracketed paste (mode 2004): a client warns before pasting several lines without it
    /// (spec §12.2).
    pub bracketed_paste: bool,
}

/// One row of a live screen.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct ScreenRow {
    /// The row's text; cells after the text are blank with the default style.
    pub text: StyledText,
    /// The row continues on the next row without a line break (soft wrap).
    pub wrapped: bool,
}

/// A change to a live screen (spec §7.4 kind 3).
///
/// With `reset`, the receiver replaces its screen with a blank one of `size` and then applies
/// the rest; without, `size` must equal the current size. `rows` replace rows by index. `title`
/// and `cwd` are present when they changed. `more` says that further parts of the same change
/// follow; a client renders once the last part has arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenUpdate {
    /// The live run.
    pub run: RunId,
    /// Start from a blank screen of `size`.
    pub reset: bool,
    /// The terminal size.
    pub size: TerminalSize,
    /// The alternate screen is shown (spec §5.4): the cell fills its pane.
    pub alternate: bool,
    /// The cursor.
    pub cursor: Cursor,
    /// Modes for rendering and input routing.
    pub modes: ScreenModes,
    /// The live cell's title (OSC 0/2), sanitized, at most [`MAX_TITLE_CHARS`] (spec §5.6).
    pub title: Option<String>,
    /// The working directory the program reported (OSC 7, OSC 9;9), for display only
    /// (spec §4.10).
    pub cwd: Option<EnvPath>,
    /// Changed rows, by index.
    pub rows: Vec<(u16, ScreenRow)>,
    /// Further parts of this change follow.
    pub more: bool,
}

/// Why a [`ScreenUpdate`] does not apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScreenError {
    /// The size changed without `reset`.
    #[error("the size changed without a reset")]
    SizeWithoutReset,
    /// A row index is outside the screen.
    #[error("row {0} is outside the screen")]
    RowOutOfRange(u16),
    /// The cursor is outside the screen.
    #[error("cursor outside the screen")]
    CursorOutOfRange,
    /// The title is too long or has control characters.
    #[error("invalid title")]
    BadTitle,
    /// A row is listed twice.
    #[error("row {0} is listed twice")]
    DuplicateRow(u16),
    /// The working directory is not a valid path.
    #[error(transparent)]
    BadCwd(PathError),
}

impl ScreenUpdate {
    /// Checks the update on its own (it comes from a program's output, spec §12.1): rows and the
    /// cursor lie within `size`, no row is listed twice, the title is at most
    /// [`MAX_TITLE_CHARS`] characters without control characters (spec §12.2), and the working
    /// directory is a valid path.
    pub fn validate(&self) -> Result<(), ScreenError> {
        let (cols, rows) = (self.size.cols(), self.size.rows());
        let mut seen = std::collections::BTreeSet::new();
        for (index, _) in &self.rows {
            if *index >= rows {
                return Err(ScreenError::RowOutOfRange(*index));
            }
            if !seen.insert(*index) {
                return Err(ScreenError::DuplicateRow(*index));
            }
        }
        if self.cursor.col >= cols || self.cursor.row >= rows {
            return Err(ScreenError::CursorOutOfRange);
        }
        if let Some(title) = &self.title
            && (title.chars().count() > MAX_TITLE_CHARS || has_control_chars(title))
        {
            return Err(ScreenError::BadTitle);
        }
        if let Some(cwd) = &self.cwd {
            cwd.validate().map_err(ScreenError::BadCwd)?;
        }
        Ok(())
    }
}

/// The state of a live screen, as a client or the daemon's relay holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    size: TerminalSize,
    rows: Vec<ScreenRow>,
    cursor: Cursor,
    modes: ScreenModes,
    alternate: bool,
    title: String,
    cwd: Option<EnvPath>,
}

impl Screen {
    /// A blank screen of `size`.
    #[must_use]
    pub fn new(size: TerminalSize) -> Self {
        Self {
            size,
            rows: vec![ScreenRow::default(); usize::from(size.rows())],
            cursor: Cursor::default(),
            modes: ScreenModes::default(),
            alternate: false,
            title: String::new(),
            cwd: None,
        }
    }

    /// The size.
    #[must_use]
    pub fn size(&self) -> TerminalSize {
        self.size
    }

    /// The rows, top to bottom.
    #[must_use]
    pub fn rows(&self) -> &[ScreenRow] {
        &self.rows
    }

    /// The cursor.
    #[must_use]
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    /// The modes.
    #[must_use]
    pub fn modes(&self) -> ScreenModes {
        self.modes
    }

    /// The alternate screen is shown.
    #[must_use]
    pub fn alternate(&self) -> bool {
        self.alternate
    }

    /// The title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The working directory last reported.
    #[must_use]
    pub fn cwd(&self) -> Option<&EnvPath> {
        self.cwd.as_ref()
    }

    /// Applies an update. On error the screen is unchanged.
    pub fn apply(&mut self, update: &ScreenUpdate) -> Result<(), ScreenError> {
        if !update.reset && update.size != self.size {
            return Err(ScreenError::SizeWithoutReset);
        }
        update.validate()?;
        if update.reset {
            *self = Screen::new(update.size);
        }
        for (index, row) in &update.rows {
            self.rows[usize::from(*index)] = row.clone();
        }
        self.cursor = update.cursor;
        self.modes = update.modes;
        self.alternate = update.alternate;
        if let Some(title) = &update.title {
            self.title.clone_from(title);
        }
        if update.cwd.is_some() {
            self.cwd.clone_from(&update.cwd);
        }
        Ok(())
    }

    /// The update that recreates this screen from nothing: what a newly subscribed or a slow
    /// client receives (spec §6.5 "the latest state of the visible screen"). Blank rows are
    /// left out.
    #[must_use]
    pub fn reset_update(&self, run: RunId) -> ScreenUpdate {
        let rows = (0u16..)
            .zip(&self.rows)
            .filter(|(_, row)| **row != ScreenRow::default())
            .map(|(index, row)| (index, row.clone()))
            .collect();
        ScreenUpdate {
            run,
            reset: true,
            size: self.size,
            alternate: self.alternate,
            cursor: self.cursor,
            modes: self.modes,
            title: (!self.title.is_empty()).then(|| self.title.clone()),
            cwd: self.cwd.clone(),
            rows,
            more: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cols: u16, rows: u16) -> TerminalSize {
        TerminalSize::new(cols, rows).unwrap()
    }

    fn row(text: &str) -> ScreenRow {
        ScreenRow { text: StyledText::plain(text).unwrap(), wrapped: false }
    }

    fn update(run: RunId, reset: bool, size: TerminalSize) -> ScreenUpdate {
        ScreenUpdate {
            run,
            reset,
            size,
            alternate: false,
            cursor: Cursor { visible: true, ..Cursor::default() },
            modes: ScreenModes::default(),
            title: None,
            cwd: None,
            rows: Vec::new(),
            more: false,
        }
    }

    #[test]
    fn a_reset_then_changed_rows_build_the_screen() {
        let run = RunId::new();
        let mut screen = Screen::new(size(80, 24));
        let mut first = update(run, true, size(100, 30));
        first.rows = vec![(0, row("Uploading")), (29, row("64%"))];
        first.title = Some("deploy".into());
        screen.apply(&first).unwrap();
        assert_eq!(screen.size(), size(100, 30));
        assert_eq!(screen.rows().len(), 30);
        assert_eq!(screen.rows()[29].text.text(), "64%");

        let mut next = update(run, false, size(100, 30));
        next.rows = vec![(29, row("100%"))];
        next.cursor = Cursor { col: 4, row: 29, visible: false, ..Cursor::default() };
        next.alternate = true;
        screen.apply(&next).unwrap();
        assert_eq!(screen.rows()[0].text.text(), "Uploading");
        assert_eq!(screen.rows()[29].text.text(), "100%");
        assert_eq!(screen.title(), "deploy", "an absent title is unchanged");
        assert!(screen.alternate());
    }

    #[test]
    fn invalid_updates_change_nothing() {
        let run = RunId::new();
        let mut screen = Screen::new(size(80, 24));
        let before = screen.clone();
        assert_eq!(
            screen.apply(&update(run, false, size(81, 24))),
            Err(ScreenError::SizeWithoutReset)
        );
        let mut bad = update(run, false, size(80, 24));
        bad.rows = vec![(24, row("x"))];
        assert_eq!(screen.apply(&bad), Err(ScreenError::RowOutOfRange(24)));
        let mut bad = update(run, false, size(80, 24));
        bad.cursor.col = 80;
        assert_eq!(screen.apply(&bad), Err(ScreenError::CursorOutOfRange));
        let mut bad = update(run, false, size(80, 24));
        bad.title = Some("x\u{7}".into());
        assert_eq!(screen.apply(&bad), Err(ScreenError::BadTitle));
        bad.title = Some("t".repeat(MAX_TITLE_CHARS + 1));
        assert_eq!(screen.apply(&bad), Err(ScreenError::BadTitle));
        assert_eq!(screen, before);
    }

    #[test]
    fn updates_are_validated_on_their_own() {
        let run = RunId::new();
        let mut twice = update(run, true, size(80, 24));
        twice.rows = vec![(1, row("a")), (1, row("b"))];
        assert_eq!(twice.validate(), Err(ScreenError::DuplicateRow(1)));
        let mut bad_cwd = update(run, true, size(80, 24));
        bad_cwd.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "relative".into() });
        assert_eq!(bad_cwd.validate(), Err(ScreenError::BadCwd(PathError::NotAbsolute)));
        let mut far = update(run, true, size(80, 24));
        far.cursor.row = 24;
        assert_eq!(far.validate(), Err(ScreenError::CursorOutOfRange));
        let mut long = update(run, true, size(80, 24));
        long.title = Some("t".repeat(MAX_TITLE_CHARS));
        assert_eq!(long.validate(), Ok(()), "1,024 characters is the limit (spec §12.2)");
    }

    #[test]
    fn a_reset_update_recreates_the_screen() {
        // Spec §6.5: a slow or new client gets the latest state, not every change.
        let run = RunId::new();
        let mut screen = Screen::new(size(80, 24));
        let mut first = update(run, true, size(80, 24));
        first.rows = vec![(3, row("a")), (7, row("b"))];
        first.title = Some("vim".into());
        first.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() });
        first.modes = ScreenModes {
            mouse: MouseTracking::Drag,
            bracketed_paste: true,
            ..ScreenModes::default()
        };
        screen.apply(&first).unwrap();
        let reset = screen.reset_update(run);
        assert_eq!(reset.rows.len(), 2, "blank rows are left out");
        let mut copy = Screen::new(size(20, 4));
        copy.apply(&reset).unwrap();
        assert_eq!(copy, screen);
    }
}
