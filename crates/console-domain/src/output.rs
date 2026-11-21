//! Output: logical lines with styles and hyperlinks, and output sizes (spec §2.1 "Output",
//! §3.8, §7.4 "Output lines", §10.3).
//!
//! A run's output is a list of logical lines indexed from 0. A line never changes once it is
//! appended, and a finished run never gains lines (spec P-06, §7.4). Lines are only ever
//! *removed*, oldest first, by retention or by an explicit clear (spec §3.10, §10.3); an
//! [`OutputSize`] says which ones are left.
//!
//! The same [`StyledText`] carries a line of finished output and a row of a live screen, so
//! that finished output and live screens agree on text and styles (spec §8.2).

use crate::ids::{CellId, RunId};
use crate::limits::{MAX_LINK_URI_BYTES, MAX_LINKS_PER_LINE, MAX_TEXT_BYTES, has_control_chars};

/// The size of an output stream as document metadata carries it (spec §7.4 kind 1: "line
/// count, byte count, longest line in cells").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OutputSize {
    /// Line segments appended so far. Line indexes are `0..lines` and count segments (see
    /// [`LogicalLine`]).
    pub lines: u64,
    /// UTF-8 bytes of text appended so far, removed lines included.
    pub bytes: u64,
    /// Width of the longest logical line, in terminal cells; a line carried as several
    /// segments counts as one.
    pub longest_line_cells: u64,
    /// Lines below this index were removed by retention or by a clear (spec §10.3: "earlier
    /// output removed"); `first_line == lines` means no line is left.
    pub first_line: u64,
    /// Why lines were removed the last time, so that a client shows the right notice (spec
    /// §10.3 "earlier output removed", "output removed by retention"). Only with `first_line`
    /// above 0; `None` there means the reason was not recorded (a daemon of client protocol 2.2).
    pub removed: Option<OutputRemoval>,
}

/// Why lines of an output stream were removed (spec §10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputRemoval {
    /// By the retention budgets (spec §10.3).
    Retention,
    /// By the user's clear (spec §3.10 "Clear output").
    Cleared,
}

impl OutputSize {
    /// True when `first_line <= lines`, and a reason for a removal only with lines removed.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.first_line <= self.lines && (self.removed.is_none() || self.first_line > 0)
    }

    /// True when `next` only appends to or removes from this size: no count goes down, and the
    /// reason of the last removal changes only with a removal.
    #[must_use]
    pub fn can_become(&self, next: &OutputSize) -> bool {
        next.lines >= self.lines
            && next.bytes >= self.bytes
            && next.longest_line_cells >= self.longest_line_cells
            && next.first_line >= self.first_line
            && self.removal_follows(next)
            && next.is_valid()
    }

    /// True when `next` differs from this size only by removing lines (a raised `first_line`,
    /// with its reason): the one change a finished stream allows (spec P-06, §10.3).
    #[must_use]
    pub fn only_removes(&self, next: &OutputSize) -> bool {
        next.lines == self.lines
            && next.bytes == self.bytes
            && next.longest_line_cells == self.longest_line_cells
            && next.first_line >= self.first_line
            && self.removal_follows(next)
            && next.is_valid()
    }

    /// The reason stays unless lines are removed: `next` raises `first_line`.
    fn removal_follows(&self, next: &OutputSize) -> bool {
        next.removed == self.removed || next.first_line > self.first_line
    }
}

/// An output stream that clients fetch lines from (spec §7.4 kind 2).
///
/// A run's output is addressed by its run. Output that belongs to no run, background output
/// (spec §4.5 rule 2) and kernel startup output (spec §4.4 item 7), is addressed by the cell
/// that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputSource {
    /// The output of a run.
    Run(RunId),
    /// The output held by an `Output` cell or a startup-output `System` cell.
    Cell(CellId),
}

/// A colour of a terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Color {
    /// The theme's default.
    #[default]
    Default,
    /// An entry of the 256-colour palette.
    Indexed(u8),
    /// A 24-bit colour.
    Rgb(u8, u8, u8),
}

/// Underline style (SGR 4 and its sub-parameters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// A single line.
    Single,
    /// A double line.
    Double,
    /// A curly line.
    Curly,
    /// A dotted line.
    Dotted,
    /// A dashed line.
    Dashed,
}

/// Text attributes other than colours and underline, as a bit set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StyleFlags(u8);

impl StyleFlags {
    /// Bold (SGR 1).
    pub const BOLD: StyleFlags = StyleFlags(1);
    /// Faint (SGR 2).
    pub const DIM: StyleFlags = StyleFlags(1 << 1);
    /// Italic (SGR 3).
    pub const ITALIC: StyleFlags = StyleFlags(1 << 2);
    /// Blinking (SGR 5).
    pub const BLINK: StyleFlags = StyleFlags(1 << 3);
    /// Foreground and background swapped (SGR 7).
    pub const INVERSE: StyleFlags = StyleFlags(1 << 4);
    /// Invisible (SGR 8).
    pub const HIDDEN: StyleFlags = StyleFlags(1 << 5);
    /// Struck through (SGR 9).
    pub const STRIKETHROUGH: StyleFlags = StyleFlags(1 << 6);
    /// Overlined (SGR 53).
    pub const OVERLINE: StyleFlags = StyleFlags(1 << 7);

    /// No attribute.
    #[must_use]
    pub const fn empty() -> Self {
        StyleFlags(0)
    }

    /// The flags from their bits; every bit is defined.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        StyleFlags(bits)
    }

    /// The bits.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// True when every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: StyleFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for StyleFlags {
    type Output = StyleFlags;

    fn bitor(self, rhs: StyleFlags) -> StyleFlags {
        StyleFlags(self.0 | rhs.0)
    }
}

/// How a run of text is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour.
    pub bg: Color,
    /// Underline colour (SGR 58); `Default` follows the foreground.
    pub underline_color: Color,
    /// Underline style.
    pub underline: Underline,
    /// Other attributes.
    pub flags: StyleFlags,
}

/// A stretch of text with one style: the next `len` bytes of the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StyleRun {
    /// Length in UTF-8 bytes; at least 1.
    pub len: u32,
    /// The style of those bytes.
    pub style: Style,
}

/// An OSC 8 hyperlink annotation on a stretch of text (spec §3.8, §5.6). It opens only on user
/// action (spec §12.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link {
    /// Offset of the first byte in the text.
    pub start: u32,
    /// Length in bytes; at least 1.
    pub len: u32,
    /// The target, as the program sent it; untrusted.
    pub uri: String,
}

/// Why a [`StyledText`] or [`LogicalLine`] was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TextError {
    /// The text is longer than [`MAX_TEXT_BYTES`].
    #[error("text exceeds {MAX_TEXT_BYTES} bytes")]
    TooLong,
    /// The text contains a control character.
    #[error("text contains a control character")]
    ControlCharacter,
    /// A style run is empty, runs past the text, or splits a character.
    #[error("style runs do not fit the text")]
    BadStyleRuns,
    /// A link is empty, out of range, splits a character, or overlaps the previous link.
    #[error("links do not fit the text")]
    BadLinks,
    /// More than [`MAX_LINKS_PER_LINE`] links.
    #[error("more than {MAX_LINKS_PER_LINE} links")]
    TooManyLinks,
    /// A link target is empty, longer than [`MAX_LINK_URI_BYTES`], or has control characters.
    #[error("link target is empty, too long, or has control characters")]
    BadUri,
    /// A marker line ([`LineKind::Cleared`]) carries text, a width, or `continues`.
    #[error("a marker line carries text, a width, or a continuation")]
    MarkerWithContent,
    /// [`LineKind::Other`] holds the value of a kind this build knows (0 is text, 1 is
    /// cleared); on the wire it would become that kind.
    #[error("an unknown line kind holds the value of a known one")]
    KnownKindAsOther,
}

/// Text with styles and hyperlinks: one output line segment or one live-screen row.
///
/// Invariants, checked by [`StyledText::new`]: the text is at most [`MAX_TEXT_BYTES`] and has no
/// control characters; style runs are non-empty, end on character boundaries, and cover at most
/// the text (bytes after the last run have the default style); links are non-empty, in order,
/// non-overlapping, on character boundaries, at most [`MAX_LINKS_PER_LINE`], each with a target
/// of 1 to [`MAX_LINK_URI_BYTES`] bytes and no control characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct StyledText {
    text: String,
    styles: Vec<StyleRun>,
    links: Vec<Link>,
}

fn boundary(text: &str, offset: u64) -> bool {
    usize::try_from(offset).is_ok_and(|o| text.is_char_boundary(o))
}

impl StyledText {
    /// Validated styled text.
    pub fn new(text: String, styles: Vec<StyleRun>, links: Vec<Link>) -> Result<Self, TextError> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(TextError::TooLong);
        }
        if has_control_chars(&text) {
            return Err(TextError::ControlCharacter);
        }
        let mut end = 0u64;
        for run in &styles {
            end += u64::from(run.len);
            if run.len == 0 || !boundary(&text, end) {
                return Err(TextError::BadStyleRuns);
            }
        }
        if links.len() > MAX_LINKS_PER_LINE {
            return Err(TextError::TooManyLinks);
        }
        let mut previous_end = 0u64;
        for link in &links {
            let start = u64::from(link.start);
            let stop = start + u64::from(link.len);
            if link.len == 0
                || start < previous_end
                || !boundary(&text, start)
                || !boundary(&text, stop)
            {
                return Err(TextError::BadLinks);
            }
            if link.uri.is_empty()
                || link.uri.len() > MAX_LINK_URI_BYTES
                || has_control_chars(&link.uri)
            {
                return Err(TextError::BadUri);
            }
            previous_end = stop;
        }
        Ok(Self { text, styles, links })
    }

    /// Unstyled text.
    pub fn plain(text: impl Into<String>) -> Result<Self, TextError> {
        Self::new(text.into(), Vec::new(), Vec::new())
    }

    /// The text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The style runs, in order from the first byte.
    #[must_use]
    pub fn styles(&self) -> &[StyleRun] {
        &self.styles
    }

    /// The hyperlinks, in order.
    #[must_use]
    pub fn links(&self) -> &[Link] {
        &self.links
    }
}

/// What a line of an output stream is (spec §5.3, §7.4 kind 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LineKind {
    /// Text the program wrote.
    #[default]
    Text,
    /// "Cleared here" (spec §5.3): during the run the program erased the display (ED 2) or the
    /// scrollback (ED 3) at this point of its output. The lines before the marker stay output;
    /// rows that were erased before they scrolled off never became output. A marker is a line of
    /// its own, so line indexes stay stable and append-only: it has no text, no width, and no
    /// `continues`, and it ends a logical line in progress even when the segment before it has
    /// `continues`. Clients show it as a separator; copy and search skip it. Consecutive clears
    /// with no line between them are one marker.
    Cleared,
    /// A marker of a kind a later protocol minor added, kept by its wire value so that whoever
    /// passes the line on (the daemon, its store) passes the same kind on: never the value of
    /// [`LineKind::Text`] (0) or [`LineKind::Cleared`] (1). Every kind but text is a marker,
    /// in this version and in every later one, so it has no text; a client that does not know
    /// the kind shows a plain separator.
    Other(i32),
}

/// One logical line of output (spec §7.4 kind 2): soft-wrapped rows joined, with styles and
/// hyperlinks. A logical line longer than [`MAX_TEXT_BYTES`] is carried as several segments;
/// each segment but the last has `continues` set, and a client joins them for wrapping, copy,
/// and search. Line indexes count segments, and marker lines ([`LineKind::Cleared`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct LogicalLine {
    /// The text of this segment.
    pub text: StyledText,
    /// Width of this segment in terminal cells, as the session host's emulator measured it.
    /// The daemon derives [`OutputSize::longest_line_cells`] from it without parsing text
    /// (spec §5.1, §14.2).
    pub cells: u32,
    /// The next line continues this one without a line break.
    pub continues: bool,
    /// Text, or a marker that is not text.
    pub kind: LineKind,
}

impl LogicalLine {
    /// A segment of text.
    #[must_use]
    pub fn segment(text: StyledText, cells: u32, continues: bool) -> Self {
        Self { text, cells, continues, kind: LineKind::Text }
    }

    /// A "cleared here" marker (spec §5.3).
    #[must_use]
    pub fn cleared() -> Self {
        Self { kind: LineKind::Cleared, ..Self::default() }
    }

    /// True for a marker line, which is not text.
    #[must_use]
    pub fn is_marker(&self) -> bool {
        self.kind != LineKind::Text
    }

    /// Checks the one invariant beyond [`StyledText`]'s: a marker line has no text, no width,
    /// and no `continues`.
    pub fn validate(&self) -> Result<(), TextError> {
        let empty = self.text == StyledText::default() && self.cells == 0 && !self.continues;
        if self.is_marker() && !empty {
            return Err(TextError::MarkerWithContent);
        }
        if let LineKind::Other(0 | 1) = self.kind {
            return Err(TextError::KnownKindAsOther);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(len: u32) -> StyleRun {
        StyleRun { len, style: Style { flags: StyleFlags::BOLD, ..Style::default() } }
    }

    fn link(start: u32, len: u32) -> Link {
        Link { start, len, uri: "https://example.com/".into() }
    }

    #[test]
    fn styled_text_accepts_runs_and_links_on_character_boundaries() {
        let text = "héllo wörld".to_owned();
        let ok = StyledText::new(text.clone(), vec![run(6), run(1)], vec![link(0, 6)]).unwrap();
        assert_eq!(ok.text(), text);
        assert_eq!(ok.styles().len(), 2);
        // "h" + "é" is 3 bytes; a run of 2 ends inside "é".
        assert_eq!(
            StyledText::new(text.clone(), vec![run(2)], vec![]),
            Err(TextError::BadStyleRuns)
        );
        assert_eq!(
            StyledText::new(text.clone(), vec![run(0)], vec![]),
            Err(TextError::BadStyleRuns)
        );
        assert_eq!(
            StyledText::new(text.clone(), vec![run(100)], vec![]),
            Err(TextError::BadStyleRuns)
        );
        assert_eq!(
            StyledText::new(text.clone(), vec![], vec![link(2, 1)]),
            Err(TextError::BadLinks)
        );
        assert_eq!(
            StyledText::new(text.clone(), vec![], vec![link(0, 3), link(1, 3)]),
            Err(TextError::BadLinks),
            "overlapping"
        );
        assert_eq!(StyledText::new(text, vec![], vec![link(0, 0)]), Err(TextError::BadLinks));
    }

    #[test]
    fn styled_text_is_bounded_and_free_of_controls() {
        assert_eq!(
            StyledText::plain("x".repeat(MAX_TEXT_BYTES)).map(|t| t.text().len()),
            Ok(MAX_TEXT_BYTES)
        );
        assert_eq!(StyledText::plain("x".repeat(MAX_TEXT_BYTES + 1)), Err(TextError::TooLong));
        assert_eq!(StyledText::plain("a\u{1b}[2J"), Err(TextError::ControlCharacter));
        let many: Vec<Link> = (0..=MAX_LINKS_PER_LINE as u32).map(|i| link(i, 1)).collect();
        assert_eq!(StyledText::new("x".repeat(64), vec![], many), Err(TextError::TooManyLinks));
        let long = Link { start: 0, len: 1, uri: "u".repeat(MAX_LINK_URI_BYTES + 1) };
        assert_eq!(StyledText::new("x".into(), vec![], vec![long]), Err(TextError::BadUri));
        let control = Link { start: 0, len: 1, uri: "http://a\u{7}".into() };
        assert_eq!(StyledText::new("x".into(), vec![], vec![control]), Err(TextError::BadUri));
    }

    #[test]
    fn output_sizes_only_grow_and_finished_ones_only_lose_lines() {
        let size = OutputSize {
            lines: 10,
            bytes: 100,
            longest_line_cells: 40,
            first_line: 0,
            removed: None,
        };
        let grown = OutputSize { lines: 12, bytes: 130, ..size };
        assert!(size.can_become(&grown));
        assert!(!grown.can_become(&size));
        let pruned = OutputSize { first_line: 4, ..size };
        assert!(size.only_removes(&pruned));
        assert!(!size.only_removes(&grown));
        assert!(!pruned.only_removes(&size), "removed lines never come back");
        assert!(!size.only_removes(&OutputSize { first_line: 11, ..size }));
        assert!(OutputSize { first_line: 10, ..size }.is_valid(), "everything removed");
    }

    #[test]
    fn the_reason_of_a_removal_comes_with_the_removal() {
        // Spec §10.3: "earlier output removed" and "output removed by retention" are told apart
        // from a clear.
        let size = OutputSize { lines: 10, bytes: 100, ..OutputSize::default() };
        let retained =
            OutputSize { first_line: 4, removed: Some(OutputRemoval::Retention), ..size };
        assert!(retained.is_valid());
        assert!(size.only_removes(&retained));
        assert!(size.can_become(&retained));
        let cleared = OutputSize { first_line: 10, removed: Some(OutputRemoval::Cleared), ..size };
        assert!(retained.only_removes(&cleared));
        // The reason changes only with a removal, and only lines removed have one.
        assert!(
            !retained
                .only_removes(&OutputSize { removed: Some(OutputRemoval::Cleared), ..retained })
        );
        assert!(!retained.can_become(&OutputSize { removed: None, lines: 11, ..retained }));
        assert!(!OutputSize { removed: Some(OutputRemoval::Cleared), ..size }.is_valid());
        // Not recorded (a daemon of 2.2): lines removed without a reason.
        assert!(OutputSize { first_line: 3, ..size }.is_valid());
        assert!(retained.can_become(&OutputSize { lines: 12, bytes: 120, ..retained }));
    }

    #[test]
    fn a_cleared_marker_is_a_line_without_content() {
        let marker = LogicalLine::cleared();
        assert!(marker.is_marker());
        assert_eq!(marker.validate(), Ok(()));
        assert_eq!(marker.text.text(), "");
        let text = LogicalLine::segment(StyledText::plain("x").unwrap(), 1, true);
        assert!(!text.is_marker());
        assert_eq!(text.validate(), Ok(()));
        for broken in [
            LogicalLine { cells: 1, ..LogicalLine::cleared() },
            LogicalLine { continues: true, ..LogicalLine::cleared() },
            LogicalLine { text: StyledText::plain("x").unwrap(), ..LogicalLine::cleared() },
        ] {
            assert_eq!(broken.validate(), Err(TextError::MarkerWithContent), "{broken:?}");
        }
        assert_eq!(LogicalLine::default().kind, LineKind::Text);
        let unknown = LogicalLine { kind: LineKind::Other(7), ..LogicalLine::default() };
        assert!(unknown.is_marker());
        assert_eq!(unknown.validate(), Ok(()));
        let with_text = LogicalLine { text: StyledText::plain("x").unwrap(), ..unknown };
        assert_eq!(with_text.validate(), Err(TextError::MarkerWithContent));
        for known in [0, 1] {
            let line = LogicalLine { kind: LineKind::Other(known), ..LogicalLine::default() };
            assert_eq!(line.validate(), Err(TextError::KnownKindAsOther));
        }
    }

    #[test]
    fn style_flags_combine() {
        let flags = StyleFlags::BOLD | StyleFlags::ITALIC;
        assert!(flags.contains(StyleFlags::BOLD));
        assert!(!flags.contains(StyleFlags::DIM));
        assert_eq!(StyleFlags::from_bits(flags.bits()), flags);
    }
}
