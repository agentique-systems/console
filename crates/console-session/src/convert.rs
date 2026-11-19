//! The emulator's output in Console's domain types (spec §5.2, §7.4): run output as logical
//! line segments, and live-screen changes as screen updates split into stream-sized parts.
//!
//! What leaves the session host is structured and bounded (spec §5.1, §10.3):
//!
//! * a logical line longer than [`MAX_TEXT_BYTES`] is carried as several segments, each but the
//!   last marked `continues`, cut at cluster boundaries ([`segments`]);
//! * text never carries a control character (spec §12.1): a control character that a library
//!   left in a cell is replaced by U+FFFD;
//! * a screen update is split into parts of about [`STREAM_TARGET_LEN`] bytes ([`screen_parts`];
//!   spec §7.2 "stream messages target 64 KiB").

use std::borrow::Cow;

use console_domain::env::EnvPath;
use console_domain::ids::RunId;
use console_domain::kernel::TerminalSize;
use console_domain::limits::MAX_TEXT_BYTES;
use console_domain::output::{
    Color, LogicalLine, Style, StyleFlags, StyleRun, StyledText, Underline,
};
use console_domain::screen::{
    Cursor, CursorShape, MouseTracking, ScreenModes, ScreenRow, ScreenUpdate,
};
use console_protocol::common::STREAM_TARGET_LEN;
use console_protocol::common::pb as common_pb;
use console_terminal as vt;
use prost::Message;

/// A colour of the emulator in the domain's terms.
fn color(color: vt::Color) -> Color {
    match color {
        vt::Color::Default => Color::Default,
        vt::Color::Indexed(index) => Color::Indexed(index),
        vt::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// A style of the emulator in the domain's terms. The emulator's underline variants map to the
/// domain's underline styles; blinking and overline are not reported by the adapter.
#[must_use]
pub fn style(style: vt::Style) -> Style {
    let attrs = style.attrs;
    let underline = if attrs.contains(vt::Attrs::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if attrs.contains(vt::Attrs::CURLY_UNDERLINE) {
        Underline::Curly
    } else if attrs.contains(vt::Attrs::DOTTED_UNDERLINE) {
        Underline::Dotted
    } else if attrs.contains(vt::Attrs::DASHED_UNDERLINE) {
        Underline::Dashed
    } else if attrs.contains(vt::Attrs::UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    };
    let mut bits = 0u8;
    for (attr, flag) in [
        (vt::Attrs::BOLD, StyleFlags::BOLD),
        (vt::Attrs::DIM, StyleFlags::DIM),
        (vt::Attrs::ITALIC, StyleFlags::ITALIC),
        (vt::Attrs::INVERSE, StyleFlags::INVERSE),
        (vt::Attrs::HIDDEN, StyleFlags::HIDDEN),
        (vt::Attrs::STRIKEOUT, StyleFlags::STRIKETHROUGH),
    ] {
        if attrs.contains(attr) {
            bits |= flag.bits();
        }
    }
    Style {
        fg: color(style.fg),
        bg: color(style.bg),
        underline_color: Color::Default,
        underline,
        flags: StyleFlags::from_bits(bits),
    }
}

/// `text` with every control character replaced by U+FFFD (spec §12.1: text that reaches a
/// client never carries one). One character stays one character, so cell counts are kept.
fn sanitized(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(text.chars().map(|c| if c.is_control() { '\u{FFFD}' } else { c }).collect())
    } else {
        Cow::Borrowed(text)
    }
}

/// The largest char boundary of `text` at or below `max`.
fn floor_boundary(text: &str, max: usize) -> usize {
    let mut at = max.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Builds styled text of at most [`MAX_TEXT_BYTES`] from pieces.
#[derive(Default)]
struct Builder {
    text: String,
    runs: Vec<StyleRun>,
    cells: u32,
}

impl Builder {
    fn room(&self) -> usize {
        MAX_TEXT_BYTES - self.text.len()
    }

    /// Appends `piece` (sanitized, and fitting [`Builder::room`]) in `style`.
    fn push(&mut self, piece: &str, style: Style, cells: u32) {
        if piece.is_empty() {
            return;
        }
        // A piece is at most `MAX_TEXT_BYTES` long, far below `u32::MAX`.
        let len = piece.len() as u32;
        match self.runs.last_mut() {
            Some(run) if run.style == style => run.len += len,
            _ => self.runs.push(StyleRun { len, style }),
        }
        self.text.push_str(piece);
        self.cells += cells;
    }

    fn take(&mut self) -> (StyledText, u32) {
        let text = std::mem::take(&mut self.text);
        let runs = std::mem::take(&mut self.runs);
        let cells = std::mem::take(&mut self.cells);
        // Not reached: the text is sanitized and at most `MAX_TEXT_BYTES` long, and every run
        // is one non-empty piece of it, so it always validates. The error is logged, never
        // passed on as text a client could misread.
        let styled = match StyledText::new(text, runs, Vec::new()) {
            Ok(styled) => styled,
            Err(error) => {
                tracing::error!(%error, "an output segment failed validation and was dropped");
                StyledText::default()
            }
        };
        (styled, cells)
    }
}

/// Appends the emulator run `run` of `text` to `builder`, starting new segments in `segments`
/// whenever the builder is full. Returns `false` (and appends nothing more) when `limit` says
/// that no further segment may be started.
fn append_run(
    builder: &mut Builder,
    segments: &mut Vec<(StyledText, u32)>,
    text: &str,
    cells: u16,
    wide: bool,
    style: Style,
    split: bool,
) -> bool {
    let piece = sanitized(text);
    let per = if wide { 2 } else { 1 };
    let chars = piece.chars().count();
    // A run is either clusters of one char each, or exactly one cluster (spec of
    // `console_terminal::StyleRun`); only the first kind may be cut between chars.
    let divisible = chars * per == usize::from(cells);
    if divisible {
        let mut rest: &str = &piece;
        while !rest.is_empty() {
            let cut = floor_boundary(rest, builder.room());
            if cut == 0 {
                if !split {
                    return false;
                }
                segments.push(builder.take());
                continue;
            }
            let (head, tail) = rest.split_at(cut);
            // At most `MAX_TEXT_BYTES` chars, far below `u32::MAX`.
            builder.push(head, style, (head.chars().count() * per) as u32);
            rest = tail;
        }
        return true;
    }
    if piece.len() > builder.room() && !builder.text.is_empty() {
        if !split {
            return false;
        }
        segments.push(builder.take());
    }
    if piece.len() <= builder.room() {
        builder.push(&piece, style, u32::from(cells));
        return true;
    }
    // One cluster longer than a whole segment (a base character with thousands of combining
    // marks): it is cut at char boundaries, and its cells are counted in its first part.
    let mut rest: &str = &piece;
    let mut first = true;
    while !rest.is_empty() {
        let cut = floor_boundary(rest, builder.room());
        if cut == 0 {
            if !split {
                return false;
            }
            segments.push(builder.take());
            continue;
        }
        let (head, tail) = rest.split_at(cut);
        builder.push(head, style, if first { u32::from(cells) } else { 0 });
        first = false;
        rest = tail;
    }
    true
}

/// A logical line of run output as the line segments the host protocol carries (spec §7.4
/// kind 2): each at most [`MAX_TEXT_BYTES`] of text, cut at cluster boundaries, every segment
/// but the last marked `continues`; the last one continues when the emulator's line does.
#[must_use]
pub fn segments(line: &vt::OutputLine) -> Vec<LogicalLine> {
    let mut builder = Builder::default();
    let mut done: Vec<(StyledText, u32)> = Vec::new();
    let mut covered = 0usize;
    for run in &line.runs {
        let (start, end) = (run.start as usize, (run.start + run.len) as usize);
        let Some(text) = line.text.get(start..end) else { continue };
        append_run(&mut builder, &mut done, text, run.cells, run.wide, style(run.style), true);
        covered = covered.max(end);
    }
    // Runs cover the text completely; text beyond them (never produced by the adapter) is kept
    // with the default style, one cell per char.
    if let Some(rest) = line.text.get(covered..).filter(|rest| !rest.is_empty()) {
        let cells = u16::try_from(rest.chars().count()).unwrap_or(u16::MAX);
        append_run(&mut builder, &mut done, rest, cells, false, Style::default(), true);
    }
    done.push(builder.take());
    let last = done.len() - 1;
    done.into_iter()
        .enumerate()
        .map(|(index, (text, cells))| LogicalLine {
            text,
            cells,
            continues: index < last || line.continues,
        })
        .collect()
}

/// A screen row of the emulator as a live-screen row. A row longer than [`MAX_TEXT_BYTES`]
/// (never in practice) is cut at a character boundary, for display only.
#[must_use]
pub fn row(row: &vt::Row) -> ScreenRow {
    let mut builder = Builder::default();
    let mut unused = Vec::new();
    for run in &row.runs {
        let (start, end) = (run.start as usize, (run.start + run.len) as usize);
        let Some(text) = row.text.get(start..end) else { continue };
        if !append_run(
            &mut builder,
            &mut unused,
            text,
            run.cells,
            run.wide,
            style(run.style),
            false,
        ) {
            break;
        }
    }
    ScreenRow { text: builder.take().0, wrapped: row.wrapped }
}

fn mouse(tracking: vt::MouseTracking) -> MouseTracking {
    match tracking {
        vt::MouseTracking::Off => MouseTracking::Off,
        vt::MouseTracking::X10 => MouseTracking::Press,
        vt::MouseTracking::Click => MouseTracking::PressRelease,
        vt::MouseTracking::Drag => MouseTracking::Drag,
        vt::MouseTracking::Motion => MouseTracking::Motion,
    }
}

fn cursor_shape(shape: vt::CursorShape) -> CursorShape {
    match shape {
        vt::CursorShape::Block => CursorShape::Block,
        vt::CursorShape::Underline => CursorShape::Underline,
        vt::CursorShape::Bar => CursorShape::Bar,
    }
}

/// A change of the emulator's screen as a live-screen update of `run` (spec §7.4 kind 3). A
/// full update becomes a reset that leaves blank rows out. `size` is the terminal size in
/// effect; the emulator never has another one. `title` and `cwd` are the live cell's title and
/// reported directory when they changed (spec §5.6; already sanitized and validated, `osc`).
#[must_use]
pub fn screen_update(
    run: RunId,
    size: TerminalSize,
    update: &vt::ScreenUpdate,
    title: Option<String>,
    cwd: Option<EnvPath>,
) -> ScreenUpdate {
    let (cols, rows) = (size.cols(), size.rows());
    let cursor = update.cursor;
    ScreenUpdate {
        run,
        reset: update.full,
        size,
        alternate: update.modes.alt_screen,
        cursor: Cursor {
            col: cursor.col.min(cols - 1),
            row: cursor.row.min(rows - 1),
            visible: cursor.visible,
            shape: cursor_shape(cursor.shape),
            blinking: cursor.blinking,
        },
        modes: ScreenModes {
            reverse_video: false,
            mouse: mouse(update.modes.mouse_tracking),
            bracketed_paste: update.modes.bracketed_paste,
        },
        title,
        cwd,
        rows: update
            .rows
            .iter()
            .filter(|(index, source)| {
                *index < rows && !(update.full && source.text.is_empty() && !source.wrapped)
            })
            .map(|(index, source)| (*index, row(source)))
            .collect(),
        more: false,
    }
}

/// `update` as wire messages of about [`STREAM_TARGET_LEN`] bytes each (spec §7.2, §7.4: "`more`
/// says that further parts of the same change follow"). The first part carries the reset, the
/// title, and the working directory; every part carries the size, cursor, and modes.
#[must_use]
pub fn screen_parts(update: &ScreenUpdate) -> Vec<common_pb::ScreenUpdate> {
    let whole = common_pb::ScreenUpdate::from(update);
    if whole.encoded_len() <= STREAM_TARGET_LEN {
        return vec![whole];
    }
    let mut template = whole.clone();
    template.rows.clear();
    let mut parts: Vec<common_pb::ScreenUpdate> = Vec::new();
    let mut current = template.clone();
    let mut size = current.encoded_len();
    for row in whole.rows {
        // Field tag, length prefix, and the row itself.
        let len = row.encoded_len() + 4;
        if size + len > STREAM_TARGET_LEN && !current.rows.is_empty() {
            parts.push(std::mem::replace(&mut current, template.clone()));
            current.reset = false;
            current.title = None;
            current.cwd = None;
            size = current.encoded_len();
        }
        size += len;
        current.rows.push(row);
    }
    parts.push(current);
    let last = parts.len() - 1;
    for (index, part) in parts.iter_mut().enumerate() {
        part.more = index < last;
    }
    parts
}

#[cfg(test)]
mod tests {
    use console_domain::screen::Screen;

    use super::*;

    fn vt_run(start: u32, text: &str, cells: u16, wide: bool) -> vt::StyleRun {
        vt::StyleRun {
            start,
            len: text.len() as u32,
            cells,
            wide,
            style: vt::Style { attrs: vt::Attrs::BOLD, ..vt::Style::default() },
        }
    }

    fn line(text: &str, runs: Vec<vt::StyleRun>, continues: bool) -> vt::OutputLine {
        vt::OutputLine { text: text.to_owned(), runs, continues }
    }

    #[test]
    fn a_short_line_is_one_segment_with_its_styles_and_cells() {
        let text = "ab中";
        let source = line(text, vec![vt_run(0, "ab", 2, false), vt_run(2, "中", 2, true)], false);
        let out = segments(&source);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text.text(), text);
        assert_eq!(out[0].cells, 4);
        assert!(!out[0].continues);
        // Equal styles merge into one run.
        assert_eq!(out[0].text.styles().len(), 1);
        assert!(out[0].text.styles()[0].style.flags.contains(StyleFlags::BOLD));
    }

    #[test]
    fn long_lines_are_cut_into_bounded_segments_at_char_boundaries() {
        // Longer than three segments, with a two-byte char straddling every multiple of the
        // limit when cut naively.
        // 60,000 bytes in 40,000 one-cell chars: one run of a 64 KiB line (`cells` is a u16).
        let text: String = std::iter::repeat_n("aé", 20_000).collect();
        let cells = u16::try_from(text.chars().count()).unwrap();
        let source = line(&text, vec![vt_run(0, &text, cells, false)], true);
        let out = segments(&source);
        assert!(out.len() >= 4, "{}", out.len());
        let joined: String = out.iter().map(|segment| segment.text.text()).collect();
        assert_eq!(joined, text, "no byte is lost or reordered");
        assert_eq!(out.iter().map(|s| s.cells).sum::<u32>(), u32::from(cells));
        for segment in &out {
            assert!(segment.text.text().len() <= MAX_TEXT_BYTES);
            assert!(segment.continues, "every segment of a continued line continues");
        }
        let ended = segments(&line(&text, vec![vt_run(0, &text, cells, false)], false));
        assert!(!ended.last().unwrap().continues);
        assert!(ended[..ended.len() - 1].iter().all(|segment| segment.continues));
    }

    #[test]
    fn control_characters_never_leave_the_host() {
        let text = "a\u{1b}b\u{85}c";
        let source = line(text, vec![vt_run(0, text, 5, false)], false);
        let out = segments(&source);
        assert_eq!(out[0].text.text(), "a\u{FFFD}b\u{FFFD}c");
        assert_eq!(out[0].cells, 5);
    }

    #[test]
    fn an_empty_line_is_one_empty_segment() {
        let out = segments(&line("", Vec::new(), false));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text.text(), "");
        assert_eq!(out[0].cells, 0);
    }

    #[test]
    fn a_large_screen_update_is_split_into_parts_that_rebuild_it() {
        let size = TerminalSize::new(1000, 300).unwrap();
        let full_row = "x".repeat(1000);
        let rows: Vec<(u16, vt::Row)> = (0..300)
            .map(|index| {
                let runs = vec![vt_run(0, &full_row, 1000, false)];
                (index, vt::Row { text: full_row.clone(), runs, wrapped: false })
            })
            .collect();
        let source = vt::ScreenUpdate {
            size: (1000, 300),
            full: true,
            rows,
            cursor: vt::CursorState { row: 299, col: 999, visible: true, ..Default::default() },
            modes: vt::Modes::default(),
        };
        let run = RunId::new();
        let update = screen_update(run, size, &source, Some("t".into()), None);
        let parts = screen_parts(&update);
        assert!(parts.len() > 3, "{}", parts.len());
        let mut screen = Screen::new(TerminalSize::new(20, 4).unwrap());
        for (index, part) in parts.iter().enumerate() {
            assert!(part.encoded_len() <= STREAM_TARGET_LEN + 2048, "{}", part.encoded_len());
            assert_eq!(part.reset, index == 0);
            assert_eq!(part.more, index + 1 < parts.len());
            let domain = ScreenUpdate::try_from(part.clone()).unwrap();
            screen.apply(&domain).unwrap();
        }
        assert_eq!(screen.size(), size);
        assert!(screen.rows().iter().all(|row| row.text.text() == full_row));
    }
}
