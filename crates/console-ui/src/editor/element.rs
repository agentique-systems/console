//! The editor's element: shapes the prompt and the text (wrapped at the editor's width, the
//! text indented past the prompt; or, for a single-line editor, on one row that scrolls
//! sideways to keep the caret in view), paints selection, text, and caret, registers the input
//! handler, and keeps the layout for movement, clicks, and the input method's candidate
//! window. Also the editor's accessibility subtree (spec §8.5).

use std::ops::Range;

use gpui::{
    A11ySubtreeBuilder, App, AvailableSpace, Bounds, ContentMask, Element, ElementId,
    ElementInputHandler, Entity, Font, GlobalElementId, Hsla, InspectorElementId, IntoElement,
    LayoutId, PaintQuad, Pixels, Point, ShapedLine, SharedString, Style, TextAlign, TextRun,
    UnderlineStyle, Window, WrappedLine, accesskit, fill, point, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation as _;

use super::InputEditor;

/// The prompt shares its row with the text while it is at most this part of the width;
/// otherwise it gets a row of its own.
const PROMPT_MAX_SHARE: f32 = 0.4;

/// Everything the element shapes, taken from the editor once per layout.
#[derive(Clone)]
pub(super) struct ShapeInput {
    pub(super) prompt: SharedString,
    pub(super) text: SharedString,
    /// The input method's composition, underlined.
    pub(super) marked: Option<Range<usize>>,
    /// The part of a history match that matches the search.
    pub(super) highlight: Option<Range<usize>>,
    pub(super) prompt_color: Hsla,
    pub(super) text_color: Hsla,
    pub(super) highlight_color: Hsla,
    pub(super) font: Font,
    pub(super) font_size: Pixels,
    pub(super) line_height: Pixels,
    pub(super) revision: u64,
    /// One row that scrolls sideways, never wrapped.
    pub(super) single_line: bool,
    /// How far the row of a single-line editor was scrolled in the last frame.
    pub(super) scroll_x: Pixels,
}

/// One line of the text (between line breaks), wrapped into rows.
pub(super) struct LaidLine {
    /// Byte offset of the line in the text.
    start: usize,
    /// Top of the line's first row, below the text's top.
    top: Pixels,
    rows: usize,
    line: WrappedLine,
}

/// The shaped prompt and text of one frame. Positions are relative to the element's top-left
/// corner unless they say otherwise.
pub(super) struct EditorLayout {
    /// The editor revision the layout shows.
    pub(super) revision: u64,
    /// The element's bounds, in window coordinates.
    pub(super) bounds: Bounds<Pixels>,
    line_height: Pixels,
    prompt: ShapedLine,
    /// One row that scrolls sideways; what lies outside the element is not painted.
    single_line: bool,
    /// How far the row of a single-line editor is scrolled sideways (0 otherwise): the prompt
    /// and the text start this much to the left.
    pub(super) scroll_x: Pixels,
    /// Where the last paint drew the prompt and the text, in window coordinates.
    pub(super) painted: Bounds<Pixels>,
    /// Where the text's rows start horizontally, scrolled.
    indent: Pixels,
    /// Where the text's first row starts vertically.
    text_top: Pixels,
    wrap_width: Pixels,
    lines: Vec<LaidLine>,
    height: Pixels,
}

impl EditorLayout {
    /// The top-left corner of the caret at `offset`.
    pub(super) fn position(&self, offset: usize) -> Option<Point<Pixels>> {
        let laid = self
            .lines
            .iter()
            .find(|laid| offset >= laid.start && offset <= laid.start + laid.line.len())?;
        let p = laid.line.position_for_index(offset - laid.start, self.line_height)?;
        Some(point(self.indent + p.x, self.text_top + laid.top + p.y))
    }

    /// The text offset nearest to a point.
    pub(super) fn offset_at(&self, p: Point<Pixels>) -> usize {
        let y = p.y - self.text_top;
        let Some(laid) = self.lines.iter().rev().find(|laid| y >= laid.top).or(self.lines.first())
        else {
            return 0;
        };
        let last_row_middle = self.line_height * laid.rows - self.line_height * 0.5;
        let local = point(p.x - self.indent, (y - laid.top).clamp(Pixels::ZERO, last_row_middle));
        let index = match laid.line.closest_index_for_position(local, self.line_height) {
            Ok(index) | Err(index) => index,
        };
        laid.start + index.min(laid.line.len())
    }

    /// The offset one row above or below `offset` at the horizontal position `goal_x`;
    /// `None` on the first (or last) row.
    pub(super) fn vertical(&self, offset: usize, goal_x: Pixels, up: bool) -> Option<usize> {
        let p = self.position(offset)?;
        let y = if up { p.y - self.line_height } else { p.y + self.line_height };
        if y < self.text_top || y >= self.height {
            return None;
        }
        Some(self.offset_at(point(goal_x, y + self.line_height * 0.5)))
    }

    /// The caret at `offset`, in window coordinates.
    pub(super) fn caret_bounds(&self, offset: usize) -> Option<Bounds<Pixels>> {
        let p = self.position(offset)?;
        Some(Bounds::new(self.bounds.origin + p, size(px(2.), self.line_height)))
    }

    /// The text of `range`, in window coordinates: its extent when it is on one row, else
    /// where it starts (the input method's candidate window goes there).
    pub(super) fn range_bounds(&self, range: Range<usize>) -> Option<Bounds<Pixels>> {
        let start = self.position(range.start)?;
        let end = self.position(range.end).unwrap_or(start);
        let origin = self.bounds.origin;
        if end.y == start.y && end.x > start.x {
            Some(Bounds::from_corners(
                origin + start,
                origin + point(end.x, end.y + self.line_height),
            ))
        } else {
            Some(Bounds::new(origin + start, size(px(2.), self.line_height)))
        }
    }

    /// The end of the prompt, in window coordinates (the caret of a history search).
    pub(super) fn prompt_end(&self) -> Bounds<Pixels> {
        Bounds::new(
            self.bounds.origin + point(self.prompt.width() - self.scroll_x, Pixels::ZERO),
            size(px(2.), self.line_height),
        )
    }

    /// Scrolls the row of a single-line editor sideways, from where it was (`previous`), as
    /// little as keeps the caret at `offset` inside `width`; never past the end of the text.
    fn scroll_to_caret(&mut self, offset: usize, width: Pixels, previous: Pixels) {
        let caret = px(2.);
        let Some(at) = self.position(offset).map(|p| p.x) else { return };
        let end = self
            .lines
            .iter()
            .map(|laid| self.indent + laid.line.width())
            .fold(Pixels::ZERO, |widest, end| widest.max(end));
        let most = (end + caret - width).max(Pixels::ZERO);
        let mut scroll = previous.min(most);
        if at + caret > scroll + width {
            scroll = at + caret - width;
        }
        if at < scroll {
            // Going left past the start of the row: a quarter of the width before the caret.
            scroll = (at - width * 0.25).max(Pixels::ZERO);
        }
        let scroll = scroll.clamp(Pixels::ZERO, most);
        self.scroll_x = scroll;
        self.indent -= scroll;
    }

    /// Quads behind the selected text; a selected line break shows as a short extension.
    fn selection_quads(&self, range: Range<usize>, color: Hsla) -> Vec<PaintQuad> {
        let mut quads = Vec::new();
        if range.is_empty() {
            return quads;
        }
        let lh = self.line_height;
        let origin = self.bounds.origin;
        for laid in &self.lines {
            let end = laid.start + laid.line.len();
            if range.end < laid.start || range.start > end {
                continue;
            }
            let a = range.start.max(laid.start) - laid.start;
            let b = range.end.min(end) - laid.start;
            let extra = if range.end > end { lh * 0.4 } else { Pixels::ZERO };
            let (Some(p1), Some(p2)) =
                (laid.line.position_for_index(a, lh), laid.line.position_for_index(b, lh))
            else {
                continue;
            };
            let top = origin.y + self.text_top + laid.top;
            let left = origin.x + self.indent;
            let row = |y: Pixels, x1: Pixels, x2: Pixels| {
                fill(
                    Bounds::from_corners(point(left + x1, top + y), point(left + x2, top + y + lh)),
                    color,
                )
            };
            if p1.y == p2.y {
                if p2.x + extra > p1.x {
                    quads.push(row(p1.y, p1.x, p2.x + extra));
                }
            } else {
                quads.push(row(p1.y, p1.x, self.wrap_width));
                let mut y = p1.y + lh;
                while y < p2.y {
                    quads.push(row(y, Pixels::ZERO, self.wrap_width));
                    y += lh;
                }
                quads.push(row(p2.y, Pixels::ZERO, p2.x + extra));
            }
        }
        quads
    }
}

/// Shapes the prompt and the text for a width.
fn shape(input: &ShapeInput, width: Pixels, window: &Window) -> EditorLayout {
    let lh = input.line_height;
    let prompt_run = TextRun {
        len: input.prompt.len(),
        font: input.font.clone(),
        color: input.prompt_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let prompt =
        window.text_system().shape_line(input.prompt.clone(), input.font_size, &[prompt_run], None);
    let own_row = !input.single_line && prompt.width() > width * PROMPT_MAX_SHARE;
    let indent = if own_row { Pixels::ZERO } else { prompt.width() };
    let text_top = if own_row { lh } else { Pixels::ZERO };
    let wrap_width = (width - indent).max(lh);
    let wrap = (!input.single_line).then_some(wrap_width);
    let runs = text_runs(input);
    let shaped = window
        .text_system()
        .shape_text(input.text.clone(), input.font_size, &runs, wrap, None)
        .unwrap_or_default();
    let mut lines = Vec::with_capacity(shaped.len());
    let (mut start, mut top) = (0, Pixels::ZERO);
    for line in shaped {
        let rows = line.wrap_boundaries().len() + 1;
        let len = line.len();
        lines.push(LaidLine { start, top, rows, line });
        start += len + 1;
        top += lh * rows;
    }
    if lines.is_empty() {
        lines.push(LaidLine { start: 0, top: Pixels::ZERO, rows: 1, line: WrappedLine::default() });
        top = lh;
    }
    EditorLayout {
        revision: input.revision,
        bounds: Bounds::default(),
        line_height: lh,
        prompt,
        single_line: input.single_line,
        scroll_x: Pixels::ZERO,
        painted: Bounds::default(),
        indent,
        text_top,
        wrap_width,
        lines,
        height: text_top + top,
    }
}

/// The text's runs: the composition underlined, a search match highlighted.
fn text_runs(input: &ShapeInput) -> Vec<TextRun> {
    let len = input.text.len();
    let mut cuts = vec![0, len];
    for range in [&input.marked, &input.highlight].into_iter().flatten() {
        cuts.push(range.start.min(len));
        cuts.push(range.end.min(len));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let inside = |range: &Option<Range<usize>>, a: usize, b: usize| {
        range.as_ref().is_some_and(|range| range.start <= a && b <= range.end)
    };
    cuts.windows(2)
        .filter(|cut| cut[1] > cut[0])
        .map(|cut| TextRun {
            len: cut[1] - cut[0],
            font: input.font.clone(),
            color: input.text_color,
            background_color: inside(&input.highlight, cut[0], cut[1])
                .then_some(input.highlight_color),
            underline: inside(&input.marked, cut[0], cut[1]).then_some(UnderlineStyle {
                color: Some(input.text_color),
                thickness: px(2.),
                wavy: false,
            }),
            strikethrough: None,
        })
        .collect()
}

/// The byte range of the first occurrence of `needle` in `haystack`, ignoring case.
pub(super) fn find_ignore_case(haystack: &str, needle: &str) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    haystack.char_indices().find_map(|(start, _)| {
        let mut rest = haystack[start..].chars();
        let mut end = start;
        for wanted in needle.chars() {
            let found = rest.next()?;
            if !found.to_lowercase().eq(wanted.to_lowercase()) {
                return None;
            }
            end += found.len_utf8();
        }
        Some(start..end)
    })
}

/// The editor's text as AccessKit text runs, one per line (a line break ends its line's run
/// and counts as one character), with the selection (spec §8.5 "the input editor as an
/// editable text field"). UI Automation's Value and Text patterns come from this.
pub(super) fn text_field_a11y(
    builder: &mut A11ySubtreeBuilder,
    text: &str,
    anchor: usize,
    head: usize,
) {
    builder.parent_node().set_value(text.to_owned());
    let mut runs = Vec::new();
    let mut start = 0;
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    for (index, line) in lines.iter().enumerate() {
        let id = builder.synthetic_node_id(("line", index));
        let mut node = accesskit::Node::new(accesskit::Role::TextRun);
        let mut lengths = characters(line);
        let mut value = (*line).to_owned();
        if index < last {
            value.push('\n');
            lengths.push(1);
        }
        node.set_value(value);
        node.set_character_lengths(lengths);
        builder.push_child(id, node);
        runs.push((id, start, *line));
        start += line.len() + 1;
    }
    let position = |offset: usize| {
        let (id, line_start, line) = runs
            .iter()
            .rev()
            .find(|(_, line_start, _)| *line_start <= offset)
            .copied()
            .unwrap_or(runs[0]);
        let within = offset.saturating_sub(line_start).min(line.len());
        let mut index = 0;
        let mut at = 0;
        for length in characters(line) {
            if at >= within {
                break;
            }
            at += usize::from(length);
            index += 1;
        }
        accesskit::TextPosition { node: id, character_index: index }
    };
    let selection = accesskit::TextSelection { anchor: position(anchor), focus: position(head) };
    builder.parent_node().set_text_selection(selection);
}

/// The byte lengths of a line's characters for AccessKit: one per grapheme, and one per
/// `char` of a grapheme longer than 255 bytes (AccessKit counts lengths in a byte each).
fn characters(line: &str) -> Vec<u8> {
    let mut lengths = Vec::new();
    for grapheme in line.graphemes(true) {
        match u8::try_from(grapheme.len()) {
            Ok(length) => lengths.push(length),
            // A char is at most 4 bytes.
            Err(_) => lengths.extend(grapheme.chars().map(|c| c.len_utf8() as u8)),
        }
    }
    lengths
}

/// The element that draws the editor's prompt and text.
pub(super) struct EditorElement {
    pub(super) editor: Entity<InputEditor>,
}

/// What prepaint hands to paint.
pub(super) struct Prepaint {
    layout: Option<EditorLayout>,
    selection: Vec<PaintQuad>,
    caret: Option<Bounds<Pixels>>,
    caret_color: Hsla,
}

impl IntoElement for EditorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.editor.read(cx).shape_input(window);
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let layout = window.request_measured_layout(style, move |known, available, window, _| {
            let width = known
                .width
                .or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                })
                .unwrap_or(px(480.));
            let layout = shape(&input, width, window);
            size(width, layout.height)
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let editor = self.editor.read(cx);
        let input = editor.shape_input(window);
        let searching = editor.search.is_some();
        let selection = if searching { 0..0 } else { editor.model.selection() };
        let head = editor.model.head();
        let selection_color: Hsla = editor.theme.selection.into();
        let caret_color: Hsla = editor.theme.caret.into();
        let mut layout = shape(&input, bounds.size.width, window);
        layout.bounds = bounds;
        if input.single_line {
            layout.scroll_to_caret(head, bounds.size.width, input.scroll_x);
        }
        let selection = layout.selection_quads(selection, selection_color);
        let caret = if searching { Some(layout.prompt_end()) } else { layout.caret_bounds(head) };
        Prepaint { layout: Some(layout), selection, caret, caret_color }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.editor.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.editor.clone()), cx);
        let Some(mut layout) = prepaint.layout.take() else {
            return;
        };
        // A single row, which is never wrapped, shows only what lies inside the element.
        let mask = layout.single_line.then_some(ContentMask { bounds });
        let widest =
            layout.lines.iter().map(|laid| laid.line.width()).fold(Pixels::ZERO, |a, b| a.max(b));
        let left = bounds.left() - layout.scroll_x;
        let right = (left + layout.prompt.width()).max(bounds.left() + layout.indent + widest);
        let drawn = Bounds::from_corners(
            point(left, bounds.top()),
            point(right, bounds.top() + layout.height),
        );
        layout.painted = mask.as_ref().map_or(drawn, |mask| drawn.intersect(&mask.bounds));
        window.with_content_mask(mask, |window| {
            for quad in prepaint.selection.drain(..) {
                window.paint_quad(quad);
            }
            let lh = layout.line_height;
            let prompt_origin = bounds.origin - point(layout.scroll_x, Pixels::ZERO);
            let _ = layout.prompt.paint(prompt_origin, lh, TextAlign::Left, None, window, cx);
            for laid in &layout.lines {
                let origin =
                    point(bounds.left() + layout.indent, bounds.top() + layout.text_top + laid.top);
                let _ = laid.line.paint(origin, lh, TextAlign::Left, None, window, cx);
            }
            if focus.is_focused(window)
                && let Some(caret) = prepaint.caret
            {
                crate::keys::place_system_caret(caret, window);
                window.paint_quad(fill(caret, prepaint.caret_color));
            }
        });
        self.editor.update(cx, |editor, _| editor.layout = Some(layout));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_ignore_case() {
        assert_eq!(find_ignore_case("Cargo Build", "build"), Some(6..11));
        assert_eq!(find_ignore_case("ÉCOLE", "éc"), Some(0..3));
        assert_eq!(find_ignore_case("abc", ""), None);
        assert_eq!(find_ignore_case("abc", "abcd"), None);
    }

    #[test]
    fn accessibility_characters_cover_every_byte() {
        assert_eq!(characters("ae\u{301}日"), vec![1, 3, 3]);
        let zalgo = format!("a{}", "\u{301}".repeat(200));
        let lengths = characters(&zalgo);
        assert_eq!(lengths.iter().map(|l| usize::from(*l)).sum::<usize>(), zalgo.len());
    }
}
