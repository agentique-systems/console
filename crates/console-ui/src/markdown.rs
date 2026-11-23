//! Markdown cells, rendered (spec §3.2, §3.7, §12.2, F-025): the source is parsed with
//! `pulldown-cmark` into rows of styled spans that the notebook draws one row high each, at the
//! pane's width. GPUI-free, so every rule here is tested without a window.
//!
//! # What the renderer refuses (spec §12.2 "Markdown rendering")
//!
//! * **No raw HTML, no script.** HTML in the source is shown as the text it is, never
//!   interpreted ([`SpanStyle::raw`]).
//! * **No images.** An image is shown as `[image: alt text]`; nothing is fetched or decoded,
//!   remote or local.
//! * **Links open only on user action**, with the target shown first: a link is a span that
//!   names its target ([`Rendered::links`]); what a click does is [`link_action`]'s to say
//!   (`http`, `https`, `mailto` and `file` open, script and data targets never, everything else
//!   asks).
//! * **Untrusted text** (a runbook may come from anywhere, spec §3.7): control characters and
//!   characters that are invisible or reorder text (bidirectional controls, zero-width
//!   characters) are shown as visible marks such as `⟨U+202E⟩`, and tabs as spaces.
//!
//! # Bounds (spec §10.3)
//!
//! At most [`MAX_SOURCE_BYTES`] of a source are read, at most [`MAX_ROWS`] rows and
//! [`MAX_LINKS`] links come out, and a link target longer than [`MAX_LINK_BYTES`] is not kept
//! (its link opens nothing). [`Rendered::cut`] says when a bound was reached.

use std::sync::Arc;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The most bytes of a Markdown source that are rendered *(tunable)*; the rest is not read.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
/// The most rows a rendered source has *(tunable)*; the last says that more was cut.
pub const MAX_ROWS: usize = 2_000;
/// The most links a rendered source keeps *(tunable)*; further links are plain text.
pub const MAX_LINKS: usize = 1_000;
/// The longest link target kept, in bytes *(tunable)*; a longer one opens nothing.
pub const MAX_LINK_BYTES: usize = 2_048;
/// Columns a nested list or a quote is indented by.
const INDENT: usize = 2;
/// The most levels of list indentation and of quote bars drawn *(tunable)*; deeper nesting is
/// drawn at this depth.
pub const MAX_DRAWN_DEPTH: usize = 8;
/// What a tab becomes.
const TAB: &str = "    ";

/// How a span is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct SpanStyle {
    /// `**strong**`.
    pub strong: bool,
    /// `*emphasis*`.
    pub emphasis: bool,
    /// `` `code` `` and code blocks: the terminal font.
    pub code: bool,
    /// `~~strikethrough~~`.
    pub strike: bool,
    /// Text the source holds as HTML, shown as it is.
    pub raw: bool,
    /// The span is the text of link `n` of [`Rendered::links`].
    pub link: Option<usize>,
}

/// A stretch of text in one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// The text, with hidden characters made visible.
    pub text: String,
    /// How it is drawn.
    pub style: SpanStyle,
}

/// What a row is part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowKind {
    /// A heading of this level, 1 to 6.
    Heading(u8),
    /// A paragraph, a list item, a quote.
    Text,
    /// A code block.
    Code,
    /// A thematic break.
    Rule,
    /// The space between two blocks.
    Blank,
    /// The row that says the rest of the source was not rendered.
    Cut,
}

/// One row of rendered Markdown, one row of text high.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// What it is part of.
    pub kind: RowKind,
    /// Its spans, left to right; a list marker or quote bar is the first.
    pub spans: Vec<Span>,
}

impl Row {
    /// The row's text, as a screen reader is given it.
    #[must_use]
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// A rendered Markdown source.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rendered {
    /// The rows, top to bottom.
    pub rows: Vec<Row>,
    /// The link targets, as the source wrote them (empty: not kept, see [`MAX_LINK_BYTES`]).
    pub links: Vec<String>,
    /// A bound was reached: the source, the rows or the links were cut.
    pub cut: bool,
}

/// What a click on a link does (spec §12.2 "Links").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAction {
    /// Open it: `http`, `https`, `mailto`, `file`.
    Open,
    /// Ask first, showing the target: any other scheme.
    Ask,
    /// Never: script and data targets, a target without a scheme, one that was not kept, or
    /// one with control characters.
    Refuse,
}

/// What a click on a link to `target` does (spec §12.2: `http`, `https`, `mailto`, and `file`
/// open without confirmation; everything else asks; Console refuses script and data targets
/// and targets it cannot place).
#[must_use]
pub fn link_action(target: &str) -> LinkAction {
    if target.is_empty() || target.chars().any(char::is_control) {
        return LinkAction::Refuse;
    }
    let Some((scheme, _)) = target.split_once(':') else { return LinkAction::Refuse };
    let valid = scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !valid {
        return LinkAction::Refuse;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "mailto" | "file" => LinkAction::Open,
        "javascript" | "vbscript" | "data" => LinkAction::Refuse,
        _ => LinkAction::Ask,
    }
}

/// What a click on a link in a program's output (a Markdown item or recognized Markdown output,
/// spec §9.1, §9.3) to `target` does: as [`link_action`], except that a `file` link opens only
/// when the output came from a kernel on this machine (`local`) and the link names a path on
/// it, never a UNC path, another host's, or one on a network drive, and never a shortcut,
/// which may lead anywhere (spec §12.2 "file (local kernels)"). A refusal says why.
pub fn output_link_action(target: &str, local: bool) -> Result<LinkAction, &'static str> {
    let action = link_action(target);
    let is_file =
        target.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"));
    if !is_file || action != LinkAction::Open {
        return Ok(action);
    }
    if !local {
        return Err("A file link opens only from a kernel on this machine.");
    }
    match file_refusal(target, network_drive) {
        Some(why) => Err(why),
        None => Ok(LinkAction::Open),
    }
}

/// What a refused file link says when it leads to another computer.
const ANOTHER_COMPUTER: &str = "A file link to another computer does not open.";
/// What a refused file link says when it names a shortcut.
const SHORTCUT: &str = "A file link to a shortcut does not open.";

/// Why a `file:` target does not open, if it does not: a host but `localhost`, a path that
/// starts with two separators (a UNC path), or what [`local_file_refusal`] refuses; written
/// plainly or percent-encoded.
fn file_refusal(target: &str, network: impl Fn(char) -> bool) -> Option<&'static str> {
    let rest = &target[target.find(':').map_or(0, |at| at + 1)..];
    let path = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find('/').unwrap_or(after.len());
            let host = &after[..end];
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return Some(ANOTHER_COMPUTER);
            }
            &after[end..]
        }
        None => rest,
    };
    let path = percent_decoded(path);
    let path = path.strip_prefix('/').unwrap_or(&path);
    if path.starts_with(['/', '\\']) {
        return Some(ANOTHER_COMPUTER);
    }
    local_file_refusal(path, network)
}

/// Why a click on a link does not open the file at `path` on this machine, a path already
/// decoded (`C:\x`, `C:/x`, or a WSL2 distribution's `\\wsl.localhost\<distro>\x` that the
/// session host resolved): a drive that `network` says is another computer's, or a shortcut
/// (`.lnk`, `.url`), which may lead anywhere (spec §12.2 "file (local kernels)"). The one rule
/// for every file link Console opens (with [`network_drive`] for this machine's drives).
#[must_use]
pub fn local_file_refusal(path: &str, network: impl Fn(char) -> bool) -> Option<&'static str> {
    let mut chars = path.chars();
    if let (Some(drive), Some(':' | '|')) = (chars.next(), chars.next())
        && drive.is_ascii_alphabetic()
        && network(drive)
    {
        return Some(ANOTHER_COMPUTER);
    }
    // A shortcut's name, however it ends (Windows drops trailing dots and spaces; a stream
    // name or a query may follow).
    let lower = path.to_ascii_lowercase();
    for extension in [".lnk", ".url"] {
        let ends_a_name = lower.match_indices(extension).any(|(at, _)| {
            lower[at + extension.len()..]
                .chars()
                .next()
                .is_none_or(|next| matches!(next, '.' | ' ' | ':' | '?' | '#' | '/' | '\\'))
        });
        if ends_a_name {
            return Some(SHORTCUT);
        }
    }
    None
}

/// `text` with its `%XX` escapes decoded (an invalid byte sequence is replaced).
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether drive `letter` is a network drive, or a `subst` of a network path or of one.
#[cfg(windows)]
pub(crate) fn network_drive(letter: char) -> bool {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, QueryDosDeviceW};
    use windows::core::PCWSTR;
    /// `GetDriveTypeW`'s answer for a network drive (`Win32_System_WindowsProgramming`).
    const DRIVE_REMOTE: u32 = 4;
    let wide = |text: String| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let remote = |letter: char| {
        let root = wide(format!("{letter}:\\"));
        // SAFETY: a NUL-terminated path that lives through the call.
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE }
    };
    if remote(letter) {
        return true;
    }
    // A `subst` drive's target: `\??\UNC\server\share\…` or `\??\Z:\…`.
    let device = wide(format!("{letter}:"));
    let mut target = [0u16; 1024];
    // SAFETY: a NUL-terminated name, and a buffer whose length the call is given.
    let written = unsafe { QueryDosDeviceW(PCWSTR(device.as_ptr()), Some(&mut target[..])) };
    let written = usize::try_from(written).unwrap_or(0).min(target.len());
    let target = String::from_utf16_lossy(&target[..written]);
    let Some(path) = target.strip_prefix(r"\??\") else { return false };
    if path.get(..4).is_some_and(|unc| unc.eq_ignore_ascii_case(r"UNC\")) {
        return true;
    }
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(other), Some(':')) if other.is_ascii_alphabetic() => {
            !other.eq_ignore_ascii_case(&letter) && remote(other)
        }
        _ => false,
    }
}

/// Elsewhere a drive letter names no drive.
#[cfg(not(windows))]
pub(crate) fn network_drive(_letter: char) -> bool {
    false
}

/// `text` with characters that are invisible or reorder text shown as `⟨U+XXXX⟩`, and tabs as
/// spaces (spec §12.2). Line breaks are kept.
#[must_use]
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str(TAB),
            c if hidden(c) => out.push_str(&format!("⟨U+{:04X}⟩", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// Whether `c` is a control character, or one that is invisible or reorders text.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{061C}'
                | '\u{FEFF}'
        )
}

/// A block being collected: its kind, what goes before its first row and its other rows, and
/// its spans (`\n` in a span breaks the row).
struct Block {
    kind: RowKind,
    first: String,
    rest: String,
    spans: Vec<Span>,
}

/// The parser's state while it reads the events.
#[derive(Default)]
struct Reader {
    blocks: Vec<Block>,
    /// The lists the reader is in: the next number of an ordered one.
    lists: Vec<Option<u64>>,
    /// The marker of the list item whose first block has not started yet.
    item: Option<String>,
    quotes: usize,
    strong: usize,
    emphasis: usize,
    strike: usize,
    /// The link the reader is in, if any.
    link: Option<usize>,
    links: Vec<String>,
    cut: bool,
}

impl Reader {
    fn style(&self, code: bool, raw: bool) -> SpanStyle {
        SpanStyle {
            strong: self.strong > 0,
            emphasis: self.emphasis > 0,
            code,
            strike: self.strike > 0,
            raw,
            link: self.link,
        }
    }

    /// The indentation and quote bars of a block that starts now: at most [`MAX_DRAWN_DEPTH`]
    /// levels of each are drawn, deeper ones flat, so that a row's lead stays short whatever
    /// the nesting.
    fn lead(&self) -> String {
        let depth = self.lists.len().saturating_sub(1).min(MAX_DRAWN_DEPTH) * INDENT;
        let mut lead = " ".repeat(depth);
        for _ in 0..self.quotes.min(MAX_DRAWN_DEPTH) {
            lead.push_str("│ ");
        }
        lead
    }

    fn start_block(&mut self, kind: RowKind) {
        let lead = self.lead();
        let (first, rest) = match self.item.take() {
            Some(marker) => {
                let pad = " ".repeat(marker.width());
                (format!("{lead}{marker}"), format!("{lead}{pad}"))
            }
            None if !self.lists.is_empty() => {
                // A later block of the same item lines up with the item's text.
                let pad = " ".repeat(INDENT);
                (format!("{lead}{pad}"), format!("{lead}{pad}"))
            }
            None => (lead.clone(), lead),
        };
        self.blocks.push(Block { kind, first, rest, spans: Vec::new() });
    }

    /// Adds text in the current style to the block being collected, starting a paragraph when
    /// none is (text in a tight list item comes without one).
    fn text(&mut self, text: &str, code: bool, raw: bool) {
        let closed = self
            .blocks
            .last()
            .is_none_or(|block| matches!(block.kind, RowKind::Blank | RowKind::Rule));
        if closed || self.item.is_some() {
            self.start_block(RowKind::Text);
        }
        let style = self.style(code, raw);
        let text = visible(text);
        if let Some(block) = self.blocks.last_mut() {
            match block.spans.last_mut() {
                Some(last) if last.style == style => last.text.push_str(&text),
                _ => block.spans.push(Span { text, style }),
            }
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                let code = self.blocks.last().is_some_and(|block| block.kind == RowKind::Code);
                self.text(&text, code, false);
            }
            Event::Code(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.text(&text, true, false);
            }
            Event::Html(text) | Event::InlineHtml(text) => self.text(&text, false, true),
            Event::FootnoteReference(name) => self.text(&format!("[^{name}]"), false, false),
            Event::SoftBreak => self.text(" ", false, false),
            Event::HardBreak => self.text("\n", false, false),
            Event::Rule => {
                self.start_block(RowKind::Rule);
                // Closed at once: the next text starts a new block.
                self.blocks.push(Block {
                    kind: RowKind::Blank,
                    first: String::new(),
                    rest: String::new(),
                    spans: Vec::new(),
                });
            }
            Event::TaskListMarker(done) => {
                self.text(if done { "[x] " } else { "[ ] " }, false, false);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => self.start_block(RowKind::Heading(level as u8)),
            Tag::CodeBlock(_) => self.start_block(RowKind::Code),
            Tag::Paragraph | Tag::HtmlBlock => self.start_block(RowKind::Text),
            Tag::BlockQuote(_) => self.quotes += 1,
            Tag::List(start) => self.lists.push(start),
            Tag::Item => {
                let marker = match self.lists.last_mut() {
                    Some(Some(next)) => {
                        let marker = format!("{next}. ");
                        *next = next.saturating_add(1);
                        marker
                    }
                    _ => "• ".to_owned(),
                };
                self.item = Some(marker);
            }
            Tag::Emphasis => self.emphasis += 1,
            Tag::Strong => self.strong += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                if self.links.len() < MAX_LINKS {
                    let keep = dest_url.len() <= MAX_LINK_BYTES;
                    self.links.push(if keep { dest_url.to_string() } else { String::new() });
                    self.link = Some(self.links.len() - 1);
                } else {
                    self.cut = true;
                }
            }
            // Nothing is fetched or decoded (spec §12.2): the alt text stands in for it.
            Tag::Image { .. } => self.text("[image: ", false, false),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::CodeBlock | TagEnd::HtmlBlock => {
                self.close_block();
            }
            // The items of a tight list follow each other without a blank row; the next item's
            // marker starts its block.
            TagEnd::Item => self.item = None,
            TagEnd::BlockQuote(_) => self.quotes = self.quotes.saturating_sub(1),
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    self.close_block();
                }
            }
            TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => self.link = None,
            TagEnd::Image => self.text("]", false, false),
            _ => {}
        }
    }

    /// Ends the block being collected: what follows starts a new one.
    fn close_block(&mut self) {
        self.item = None;
        if self.blocks.last().is_some_and(|block| block.kind != RowKind::Blank) {
            self.blocks.push(Block {
                kind: RowKind::Blank,
                first: String::new(),
                rest: String::new(),
                spans: Vec::new(),
            });
        }
    }
}

/// Renders a Markdown source at `cols` columns (see the module documentation).
#[must_use]
pub fn render(source: &str, cols: u32) -> Rendered {
    let mut end = source.len().min(MAX_SOURCE_BYTES);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut reader = Reader { cut: end < source.len(), ..Reader::default() };
    for event in Parser::new_ext(&source[..end], options) {
        reader.event(event);
    }
    let width = usize::try_from(cols).unwrap_or(usize::MAX).max(8);
    let mut rows = Vec::new();
    let mut cut = reader.cut;
    let mut previous_blank = true;
    for block in reader.blocks {
        // One blank row between blocks; none at the start, the end, or twice in a row.
        if block.kind == RowKind::Blank {
            if !previous_blank {
                rows.push(Row { kind: RowKind::Blank, spans: Vec::new() });
                previous_blank = true;
            }
            continue;
        }
        if block.spans.is_empty() && block.kind != RowKind::Rule {
            continue;
        }
        previous_blank = false;
        if wrap_block(&block, width, &mut rows) || rows.len() > MAX_ROWS {
            cut = true;
            break;
        }
    }
    while rows.last().is_some_and(|row| row.kind == RowKind::Blank) {
        rows.pop();
    }
    if cut {
        rows.truncate(MAX_ROWS - 1);
        let span =
            Span { text: "… (the rest is not shown)".to_owned(), style: SpanStyle::default() };
        rows.push(Row { kind: RowKind::Cut, spans: vec![span] });
    }
    Rendered { rows, links: reader.links, cut }
}

/// The rows of one block at `width` columns: its spans broken at `\n` and wrapped at spaces,
/// a word wider than a row broken between grapheme clusters. Stops, returning true, once there
/// are more than [`MAX_ROWS`] rows: one block cannot make more.
fn wrap_block(block: &Block, width: usize, rows: &mut Vec<Row>) -> bool {
    if block.kind == RowKind::Rule {
        let lead = block.first.width();
        let rule = "─".repeat(width.saturating_sub(lead).max(1));
        let spans = vec![
            Span { text: block.first.clone(), style: SpanStyle::default() },
            Span { text: rule, style: SpanStyle::default() },
        ];
        rows.push(Row { kind: RowKind::Rule, spans });
        return false;
    }
    let start = rows.len();
    let mut line = Row { kind: block.kind, spans: Vec::new() };
    let mut used = push_lead(&mut line, &block.first);
    let code = block.kind == RowKind::Code;
    // Ends the row: a wrapped row loses the spaces at its end.
    let finish = |row: Row, rows: &mut Vec<Row>| {
        let mut row = row;
        if !code && let Some(last) = row.spans.last_mut() {
            let kept = last.text.trim_end().len();
            last.text.truncate(kept);
        }
        row.spans.retain(|span| !span.text.is_empty());
        rows.push(row);
    };
    let mut fresh = true;
    for span in &block.spans {
        for (n, piece) in span.text.split('\n').enumerate() {
            if n > 0 {
                finish(
                    std::mem::replace(&mut line, Row { kind: block.kind, spans: Vec::new() }),
                    rows,
                );
                if rows.len() > MAX_ROWS {
                    return true;
                }
                used = push_lead(&mut line, &block.rest);
                fresh = true;
            }
            // Words with the spaces before them; code keeps its spaces as they are.
            for word in piece.split_word_bounds() {
                let space = word.chars().all(char::is_whitespace);
                if fresh && space && !code {
                    continue;
                }
                let w = word.width();
                if used + w > width && !fresh {
                    finish(
                        std::mem::replace(&mut line, Row { kind: block.kind, spans: Vec::new() }),
                        rows,
                    );
                    if rows.len() > MAX_ROWS {
                        return true;
                    }
                    used = push_lead(&mut line, &block.rest);
                    if space && !code {
                        fresh = true;
                        continue;
                    }
                }
                if used + w <= width {
                    push_text(&mut line, word, span.style);
                    used += w;
                } else {
                    // Wider than a row: broken between grapheme clusters.
                    for grapheme in word.graphemes(true) {
                        let g = grapheme.width();
                        if used + g > width && used > block.rest.width() {
                            let next = Row { kind: block.kind, spans: Vec::new() };
                            finish(std::mem::replace(&mut line, next), rows);
                            if rows.len() > MAX_ROWS {
                                return true;
                            }
                            used = push_lead(&mut line, &block.rest);
                        }
                        push_text(&mut line, grapheme, span.style);
                        used += g;
                    }
                }
                fresh = false;
            }
        }
    }
    // A block that ends with a line break (a code block does) has no empty row after it.
    if rows.len() > start && line.text() == block.rest {
        return false;
    }
    finish(line, rows);
    rows.len() > MAX_ROWS
}

/// Puts a block's lead (indentation, quote bars, list marker) at the start of a row; returns
/// its width.
fn push_lead(row: &mut Row, lead: &str) -> usize {
    if !lead.is_empty() {
        row.spans.push(Span { text: lead.to_owned(), style: SpanStyle::default() });
    }
    lead.width()
}

fn push_text(row: &mut Row, text: &str, style: SpanStyle) {
    match row.spans.last_mut() {
        Some(last) if last.style == style => last.text.push_str(text),
        _ => row.spans.push(Span { text: text.to_owned(), style }),
    }
}

/// The rendered rows of a source, shared between frames.
pub type SharedRendered = Arc<Rendered>;

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rendered: &Rendered) -> Vec<String> {
        rendered.rows.iter().map(Row::text).collect()
    }

    #[test]
    fn headings_paragraphs_and_emphasis() {
        let rendered = render("# Deploy\n\nRun **after** the *build*.\n\n## Then\nok", 80);
        assert_eq!(texts(&rendered), ["Deploy", "", "Run after the build.", "", "Then", "", "ok"]);
        assert_eq!(rendered.rows[0].kind, RowKind::Heading(1));
        assert_eq!(rendered.rows[4].kind, RowKind::Heading(2));
        assert_eq!(rendered.rows[5].kind, RowKind::Blank);
        let strong = &rendered.rows[2].spans[1];
        assert_eq!(strong.text, "after");
        assert!(strong.style.strong && !strong.style.emphasis);
        assert!(rendered.rows[2].spans[3].style.emphasis);
        assert!(!rendered.cut);
    }

    #[test]
    fn lists_quotes_code_and_rules() {
        let rendered = render(
            "- one\n- two\n\n1. a\n2. b\n\n> quoted\n\n```\nfn x() {\n  1\n}\n```\n\n---",
            80,
        );
        assert_eq!(
            texts(&rendered),
            ["• one", "• two", "", "1. a", "2. b", "", "│ quoted", "", "fn x() {", "  1", "}", "",]
                .into_iter()
                .map(str::to_owned)
                .chain(std::iter::once("─".repeat(80)))
                .collect::<Vec<_>>()
        );
        assert_eq!(rendered.rows[8].kind, RowKind::Code);
        assert!(rendered.rows[8].spans.iter().all(|span| span.style.code));
        assert_eq!(rendered.rows.last().map(|row| row.kind), Some(RowKind::Rule));
    }

    /// Spec §12.2: HTML is shown as text, never interpreted; an image is never fetched.
    #[test]
    fn html_is_text_and_images_are_not_loaded() {
        let rendered = render(
            "<script>alert(1)</script>\n\nSee <b>this</b> ![a cat](https://example.com/cat.png)",
            80,
        );
        let all = texts(&rendered).join("\n");
        assert!(all.contains("<script>alert(1)</script>"), "{all}");
        assert!(all.contains("<b>this</b>"), "{all}");
        assert!(all.contains("[image: a cat]"), "{all}");
        assert!(!all.contains("cat.png"), "the image's target is not shown as content: {all}");
        assert!(rendered.links.is_empty(), "an image is not a link");
        let raw: Vec<&Span> =
            rendered.rows.iter().flat_map(|row| &row.spans).filter(|s| s.style.raw).collect();
        assert!(raw.iter().any(|span| span.text.contains("<script>")), "{raw:?}");
    }

    /// Spec §12.2: a link names its target, and what a click does depends on its scheme.
    #[test]
    fn links_name_their_targets_and_open_only_by_policy() {
        let rendered = render("[docs](https://example.com/docs) and [x](javascript:alert(1))", 80);
        assert_eq!(rendered.links, ["https://example.com/docs", "javascript:alert(1)"]);
        let linked: Vec<(String, Option<usize>)> = rendered.rows[0]
            .spans
            .iter()
            .filter(|span| span.style.link.is_some())
            .map(|span| (span.text.clone(), span.style.link))
            .collect();
        assert_eq!(linked, [("docs".to_owned(), Some(0)), ("x".to_owned(), Some(1))]);
        assert_eq!(link_action("https://example.com"), LinkAction::Open);
        assert_eq!(link_action("HTTP://example.com"), LinkAction::Open);
        assert_eq!(link_action("mailto:a@example.com"), LinkAction::Open);
        assert_eq!(link_action("file:///C:/src/notes.md"), LinkAction::Open);
        assert_eq!(link_action("ftp://example.com"), LinkAction::Ask);
        assert_eq!(link_action("vscode://file/x"), LinkAction::Ask);
        assert_eq!(link_action("javascript:alert(1)"), LinkAction::Refuse);
        assert_eq!(link_action("JavaScript:alert(1)"), LinkAction::Refuse);
        assert_eq!(link_action("data:text/html,<b>"), LinkAction::Refuse);
        assert_eq!(link_action("notes.md"), LinkAction::Refuse);
        assert_eq!(link_action("1http://x"), LinkAction::Refuse);
        assert_eq!(link_action("https://a\u{7}b"), LinkAction::Refuse);
        assert_eq!(link_action(""), LinkAction::Refuse);
        // A target longer than the bound is not kept: its link opens nothing.
        let long = format!("[x](https://example.com/{})", "a".repeat(MAX_LINK_BYTES));
        assert_eq!(render(&long, 80).links, [String::new()]);
    }

    /// Spec §12.2: text that hides or reorders characters is shown with visible marks.
    #[test]
    fn hidden_characters_are_made_visible() {
        let rendered = render("abc\u{202E}def\u{200B}\tx", 80);
        assert_eq!(texts(&rendered), ["abc⟨U+202E⟩def⟨U+200B⟩    x"]);
    }

    #[test]
    fn paragraphs_wrap_at_the_width_and_long_words_break() {
        let rendered = render("alpha beta gamma delta", 12);
        assert_eq!(texts(&rendered), ["alpha beta", "gamma delta"]);
        let rendered = render(&"x".repeat(20), 8);
        assert_eq!(texts(&rendered), ["xxxxxxxx", "xxxxxxxx", "xxxx"]);
        // Wide characters take two columns.
        let rendered = render("漢字漢字漢字", 8);
        assert_eq!(texts(&rendered), ["漢字漢字", "漢字"]);
        // A list item's later rows line up with its text.
        let rendered = render("- alpha beta gamma", 12);
        assert_eq!(texts(&rendered), ["• alpha beta", "  gamma"]);
        for row in &rendered.rows {
            assert!(row.text().width() <= 12, "{:?}", row.text());
        }
    }

    /// Spec §10.3: a huge source is bounded in what is read and in rows.
    #[test]
    fn huge_sources_are_bounded() {
        let source = "line\n\n".repeat(100_000);
        let rendered = render(&source, 80);
        assert!(rendered.cut);
        assert!(rendered.rows.len() <= MAX_ROWS, "{}", rendered.rows.len());
        assert_eq!(rendered.rows.last().map(|row| row.kind), Some(RowKind::Cut));
        let many = "[a](https://e.com) ".repeat(MAX_LINKS + 10);
        let rendered = render(&many, 80);
        assert!(rendered.links.len() <= MAX_LINKS);
        assert!(rendered.cut);
        // Not cut inside a character.
        let source = "é".repeat(MAX_SOURCE_BYTES);
        assert!(render(&source, 80).cut);
    }

    /// Deep nesting is drawn at most [`MAX_DRAWN_DEPTH`] levels deep, so a row's lead stays
    /// short; and one block cannot make more than [`MAX_ROWS`] rows.
    #[test]
    fn deep_nesting_and_long_blocks_are_bounded() {
        let source = format!("{}{}", ">".repeat(32_000), "a ".repeat(16_000));
        let rendered = render(&source, 8);
        assert!(rendered.rows.len() <= MAX_ROWS);
        assert!(rendered.cut, "one block of 16,000 words at 8 columns");
        for row in &rendered.rows {
            assert!(row.text().len() <= 4 * MAX_DRAWN_DEPTH * 2 + 64, "{}", row.text().len());
        }
        let lists: String = (0..200).map(|n| format!("{}- item\n", "  ".repeat(n))).collect();
        let rendered = render(&lists, 400);
        let mut bullets = 0;
        for row in &rendered.rows {
            let text = row.text();
            if let Some(at) = text.find('•') {
                bullets += 1;
                assert!(text[..at].width() <= INDENT * MAX_DRAWN_DEPTH, "{text:?}");
            }
        }
        assert!(bullets > MAX_DRAWN_DEPTH, "{bullets} items");
    }

    /// Spec §12.2 "file (local kernels)": a `file` link of a program's output opens only from a
    /// kernel on this machine and only to a path on it.
    #[test]
    fn output_file_links_open_only_locally() {
        assert_eq!(output_link_action("file:///C:/notes.txt", true), Ok(LinkAction::Open));
        assert_eq!(output_link_action("file://localhost/C:/x", true), Ok(LinkAction::Open));
        assert!(output_link_action("file:///C:/notes.txt", false).is_err());
        for unc in [
            "file://server/share/x",
            "file:////server/share/x",
            "file:///\\\\server\\share",
            "file:%5C%5Cserver%5Cshare",
            "FILE://Server/x",
        ] {
            assert!(output_link_action(unc, true).is_err(), "{unc}");
        }
        assert_eq!(output_link_action("https://e.com", false), Ok(LinkAction::Open));
        assert_eq!(output_link_action("javascript:x", true), Ok(LinkAction::Refuse));
    }

    /// Review: a file link on a network drive, or to a shortcut, does not open.
    #[test]
    fn file_links_to_network_drives_and_shortcuts_do_not_open() {
        let network = |drive: char| drive.eq_ignore_ascii_case(&'z');
        assert_eq!(file_refusal("file:///C:/notes.txt", network), None);
        for remote in ["file:///Z:/share/x", "file:///z|/x", "file:///Z%3A/x", "file:Z:/x"] {
            assert_eq!(
                file_refusal(remote, network),
                Some("A file link to another computer does not open."),
                "{remote}"
            );
        }
        for shortcut in [
            "file:///C:/Users/me/Desktop/app.lnk",
            "file:///C:/x/Site.URL",
            "file:///C:/x/app.lnk.",
            "file:///C:/x/app.lnk%20",
            "file:///C:/x/app%2Elnk",
            "file:///C:/x/app.lnk::$DATA",
            "file:///C:/x/app.url?x",
        ] {
            assert_eq!(
                file_refusal(shortcut, network),
                Some("A file link to a shortcut does not open."),
                "{shortcut}"
            );
        }
        assert_eq!(file_refusal("file:///C:/x/links.lnkfile", network), None);
        assert_eq!(file_refusal("file:///C:/x/curly.txt", network), None);
        assert_eq!(percent_decoded("a%2Fb%zz%4"), "a/b%zz%4");
    }

    #[test]
    fn an_empty_source_has_no_rows() {
        assert_eq!(render("", 80).rows, []);
        assert_eq!(render("\n\n", 80).rows, []);
    }
}
