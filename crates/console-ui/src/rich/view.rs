//! The elements of typed output items and recognized views (spec §8.5, §9.1–§9.3, §11 of the
//! brief's accessibility rules), drawn below a cell's output.
//!
//! * **Only what is in view is built**: of each block, only its rows inside the window; of a
//!   table, only its columns that fit the pane, starting at the column the keyboard is on.
//! * **Text is text** (spec §12.2): every string an item carries is shown as plain text with
//!   hidden characters made visible, a table's cells bounded in what is drawn and named; a
//!   Markdown link shows its target on hover and opens only when clicked, by the pane's policy
//!   for output ([`RichAction::OpenLink`]).
//! * **Accessibility (spec §8.5).** A table is a grid with its row and column counts, a header
//!   row of column headers (named with their sort), and rows of cells, the rows in view only,
//!   each with its index. An image is an image named by its fallback text. An error item is a
//!   group named by its reason and fallback text, a polite live region the first time it is
//!   shown, so that it is announced once; at most one is announced a frame, and the pane rate
//!   limits frames that announce ([`ItemPainter::announce_left`]).
//! * **Keyboard.** A table takes the focus on a click or by Tab; Left and Right move between
//!   its columns, Enter or Space sorts by the column (ascending, descending, none), Ctrl+C
//!   copies it as tab-separated text. Its header cells sort on a click.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use console_domain::ids::{CellId, ItemId};
use console_domain::item::{ItemState, OutputItem};
use gpui::{
    AnyElement, App, Context, Div, FocusHandle, Font, FontWeight, Global, KeyDownEvent, Pixels,
    Render, RenderImage, Role, SharedString, Stateful, Window, div, img, prelude::*, px, rgb,
};
use unicode_width::UnicodeWidthStr;

use super::recognize::Format;
use super::store::{Block, Body, ImageState, RecognizedView, RichStore, SharedRich, TableKey};
use super::table::{Sort, SortDirection, TableView, fit};
use crate::daemon::display_line;
use crate::markdown::{self, Rendered, RowKind};

/// Colours of the items' chrome; never the only cue (every state is also said in text).
mod color {
    pub const BORDER: u32 = 0x45475a;
    pub const FOCUSED: u32 = 0x89b4fa;
    pub const MUTED: u32 = 0xa6adc8;
    pub const TITLE: u32 = 0xbac2de;
    pub const ERROR: u32 = 0xf38ba8;
    pub const HEADER_BG: u32 = 0x313244;
    pub const COLUMN_BG: u32 = 0x45475a;
    pub const LINK: u32 = 0x89b4fa;
    pub const HEADING: u32 = 0xf5c2e7;
    pub const BUTTON_TEXT: u32 = 0xcdd6f4;
    pub const TIP_BG: u32 = 0x11111b;
}

/// The longest accessible name made of an item's text, in columns *(tunable)*: the whole text
/// is what search, copy, and export see.
const LABEL_COLS: usize = 1000;

/// What a click or a key on an item asks the pane to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichAction {
    /// Sort a table by a column (ascending, descending, none).
    Sort {
        /// The table.
        key: TableKey,
        /// The column.
        column: usize,
    },
    /// Move the keyboard to the column before (`-1`) or after (`1`).
    MoveColumn {
        /// The table.
        key: TableKey,
        /// Which way.
        step: isize,
    },
    /// Copy a table as tab-separated text.
    Copy(TableKey),
    /// Give a table the keyboard focus.
    Focus(TableKey),
    /// Switch a cell between its output and its rendered view.
    ToggleView(CellId),
    /// Open a link of Markdown, as the user clicked it.
    OpenLink(String),
}

/// Carries a [`RichAction`] to the pane.
pub type RichHandler = Rc<dyn Fn(RichAction, &mut Window, &mut App)>;

/// The bounds every pane of the window's process shares (spec §9.5: per kernel session): the
/// panes take their handle from this global.
#[derive(Default)]
pub struct RichGlobal(pub SharedRich);

impl Global for RichGlobal {}

/// A link's target, shown on hover (spec §12.2 "with the target shown on hover").
struct LinkTip(SharedString);

impl Render for LinkTip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_1()
            .bg(rgb(color::TIP_BG))
            .text_color(rgb(color::BUTTON_TEXT))
            .text_xs()
            .child(self.0.clone())
    }
}

/// The element ID of an item: `console.item.<id>`.
#[must_use]
pub fn item_id(item: ItemId) -> String {
    format!("console.item.{item}")
}

/// The element ID of a part of an item: `console.item.<id>.<part>`.
#[must_use]
pub fn item_part_id(item: ItemId, part: &str) -> String {
    format!("console.item.{item}.{part}")
}

/// The element ID of a cell's switch between its output and its rendered view.
#[must_use]
pub fn view_switch_id(cell: CellId) -> String {
    format!("console.cell.{cell}.view-switch")
}

/// The element ID of a cell's rendered view.
#[must_use]
pub fn rendered_view_id(cell: CellId) -> String {
    format!("console.cell.{cell}.rendered")
}

/// The element ID prefix of a table: its grid is `<prefix>.grid`.
fn table_prefix(key: TableKey, cell: CellId) -> String {
    match key {
        TableKey::Item(item) => item_id(item),
        TableKey::Run(_) => rendered_view_id(cell),
    }
}

/// An element with an ID that is its accessibility ID and its debug selector.
fn identified(id: String) -> Stateful<Div> {
    let selector = id.clone();
    div().id(SharedString::from(id.clone())).accessibility_id(id).debug_selector(move || selector)
}

/// What the items of one frame are drawn with.
pub struct ItemPainter<'a> {
    /// The items and views as read.
    pub store: &'a RichStore,
    /// The decoded images the pane holds.
    pub images: &'a HashMap<ItemId, Arc<RenderImage>>,
    /// The focus handle of each table shown.
    pub focus: &'a HashMap<TableKey, FocusHandle>,
    /// The table that has the keyboard focus, if any.
    pub focused: Option<TableKey>,
    /// The item whose fallback text holds the find's current match, if any.
    pub current: Option<ItemId>,
    /// Error items announced already (spec §8.5: once).
    pub announced: &'a mut HashSet<ItemId>,
    /// Error items that may still be announced in this frame (the pane gives 0 or 1).
    pub announce_left: usize,
    /// The terminal font.
    pub font: &'a Font,
    /// Its size.
    pub font_size: Pixels,
    /// A row's height, in logical pixels.
    pub row_px: f32,
    /// A terminal column's width, in logical pixels.
    pub cell_px: f32,
    /// The columns across the pane.
    pub cols: u32,
    /// What clicks and keys ask for.
    pub on_action: RichHandler,
}

impl ItemPainter<'_> {
    /// What cell `cell` shows below its output: `blocks` with their rows, of which rows
    /// `visible` (counted from the first block's first row) are in the window.
    pub fn blocks(
        &mut self,
        cell: CellId,
        blocks: &[(Block, u64)],
        items: &[&OutputItem],
        visible: &Range<u64>,
    ) -> Vec<AnyElement> {
        let mut parts = Vec::new();
        let mut start = 0u64;
        for (block, rows) in blocks {
            let end = start + rows;
            if end > visible.start && start < visible.end {
                let inner = visible.start.saturating_sub(start)..visible.end.min(end) - start;
                let element = match block {
                    Block::Switch { run: _, format, on } => self.switch(cell, *format, *on),
                    Block::Recognized { run } => self.recognized(cell, *run, &inner),
                    Block::Item { item } => match items.iter().find(|found| found.id == *item) {
                        Some(found) => self.item(cell, found, &inner),
                        None => div().into_any_element(),
                    },
                };
                parts.push(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(start as f32 * self.row_px))
                        .h(px(*rows as f32 * self.row_px))
                        .overflow_hidden()
                        .child(element)
                        .into_any_element(),
                );
            }
            start = end;
        }
        parts
    }

    /// The switch row of a recognized output (spec §9.3): what it was recognized as, and a
    /// toggle button between the plain output (the default) and the rendered view.
    fn switch(&mut self, cell: CellId, format: Format, on: bool) -> AnyElement {
        let on_action = Rc::clone(&self.on_action);
        let face = if on { "Show output" } else { format.offer() };
        let button = identified(view_switch_id(cell))
            .role(Role::Button)
            .aria_label(format.offer())
            .aria_toggled(if on { gpui::Toggled::True } else { gpui::Toggled::False })
            .aria_description(format!(
                "The output is valid {}; the view never changes it.",
                format.name()
            ))
            .tab_index(0)
            .flex_none()
            .px_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(color::BORDER))
            .focus(|style| style.border_color(rgb(color::FOCUSED)))
            .text_xs()
            .text_color(rgb(color::BUTTON_TEXT))
            .cursor_pointer()
            .on_click(move |_, window, cx| on_action(RichAction::ToggleView(cell), window, cx))
            .child(face);
        div()
            .h(px(self.row_px))
            .flex()
            .items_center()
            .gap_2()
            .overflow_hidden()
            .text_color(rgb(color::MUTED))
            .child(format!("{} output", format.name()))
            .child(button)
            .into_any_element()
    }

    /// A run's rendered view in place of its output: a table or Markdown.
    fn recognized(
        &mut self,
        cell: CellId,
        run: console_domain::ids::RunId,
        rows: &Range<u64>,
    ) -> AnyElement {
        let id = rendered_view_id(cell);
        match self.store.recognized_view(run).map(Arc::as_ref) {
            Some(RecognizedView::Table(table)) => {
                let table = Arc::clone(table);
                self.table(cell, TableKey::Run(run), &table, rows, 0)
            }
            Some(RecognizedView::Markdown { rendered, .. }) => {
                let rendered = Arc::clone(rendered);
                identified(id.clone())
                    .role(Role::Group)
                    .aria_label("Output rendered as Markdown")
                    .relative()
                    .size_full()
                    .children(self.rows(&id, &rendered, rows, 0))
                    .into_any_element()
            }
            None => div().into_any_element(),
        }
    }

    /// One item: its title row, then its body.
    fn item(&mut self, cell: CellId, item: &OutputItem, rows: &Range<u64>) -> AnyElement {
        let id = item_id(item.id);
        let view = self.store.view(item.id).cloned();
        let image = self.store.image(item.id);
        // Why it shows its fallback text, if it does.
        let error = match (&item.state, view.as_deref(), image) {
            (ItemState::Error(reason), _, _) => Some(reason.clone()),
            (_, Some(view), _) if view.error.is_some() => view.error.clone(),
            (_, Some(view), Some(ImageState::Refused(refusal)))
                if matches!(view.body, Body::Image(_)) =>
            {
                Some(refusal.to_string())
            }
            _ => self.store.failure(item.id).map(str::to_owned),
        };
        let fallback: String = match view.as_deref() {
            Some(view) => display_line(&view.fallback, LABEL_COLS),
            None => display_line(&item.fallback_preview, LABEL_COLS),
        };
        let title = self.title(item, view.as_deref().map(|v| &v.body), error.as_deref());
        let mut element = identified(id.clone()).relative().size_full();
        if self.current == Some(item.id) {
            // Find's current match is in this item's text (it says so in the find bar too).
            element = element.border_1().border_color(rgb(color::FOCUSED));
        }
        element = match (&error, view.as_deref().map(|v| &v.body)) {
            (Some(reason), _) => {
                let first = self.announce_left > 0 && self.announced.insert(item.id);
                if first {
                    self.announce_left -= 1;
                }
                let element = element
                    .role(Role::Group)
                    .aria_label(format!("Error: {}", display_line(reason, 200)))
                    .aria_description(fallback.clone());
                if first {
                    element.a11y_synthetic_children(|subtree| {
                        subtree.parent_node().set_live(gpui::accesskit::Live::Polite);
                    })
                } else {
                    element
                }
            }
            (None, Some(Body::Image(_))) => element.role(Role::Group).aria_label("Image"),
            (None, Some(Body::Table(_))) => element.role(Role::Group).aria_label("Table"),
            (None, Some(Body::Markdown(_))) => element.role(Role::Group).aria_label("Markdown"),
            _ => element.role(Role::Group).aria_label("Text"),
        };
        let mut children: Vec<AnyElement> = Vec::new();
        if rows.start == 0 {
            children.push(title);
        }
        let body_rows = rows.start.saturating_sub(1)..rows.end.saturating_sub(1);
        let top = 1;
        match (view, error) {
            (None, _) => {
                // Not read yet: its preview, as text.
                let preview = Arc::new(super::text::text_rows(&item.fallback_preview, self.cols));
                children.extend(self.rows(&id, &preview, &body_rows, top));
            }
            (Some(view), Some(_)) => {
                let rows = Arc::clone(&view.fallback_rows);
                children.extend(self.rows(&id, &rows, &body_rows, top));
            }
            (Some(view), None) => match &view.body {
                Body::Table(table) => {
                    let table = Arc::clone(table);
                    children.push(self.table(
                        cell,
                        TableKey::Item(item.id),
                        &table,
                        &body_rows,
                        top,
                    ));
                }
                Body::Markdown(rendered) | Body::Text(rendered) => {
                    let rendered = Arc::clone(rendered);
                    children.extend(self.rows(&id, &rendered, &body_rows, top));
                }
                Body::Image(_) => children.push(self.image(item.id, &fallback, top, image)),
            },
        }
        element.children(children).into_any_element()
    }

    /// The title row of an item: what it is, its size, and its actions; an error's reason.
    fn title(&self, item: &OutputItem, body: Option<&Body>, error: Option<&str>) -> AnyElement {
        let row = div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(self.row_px))
            .flex()
            .items_center()
            .gap_2()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_xs()
            .text_color(rgb(color::TITLE));
        if let Some(reason) = error {
            let kind = display_line(&item.kind, 64);
            return row
                .text_color(rgb(color::ERROR))
                .child(format!("⚠ Error ({kind}): {}", display_line(reason, 200)))
                .into_any_element();
        }
        match body {
            Some(Body::Table(table)) => {
                let key = TableKey::Item(item.id);
                let sorted = self.store.sort_of(key).map(|sort| sort_words(table, sort));
                let on_action = Rc::clone(&self.on_action);
                let copy = identified(item_part_id(item.id, "copy"))
                    .role(Role::Button)
                    .aria_label("Copy table")
                    .aria_description("Copies the table as tab-separated text.")
                    .tab_index(0)
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(color::BORDER))
                    .focus(|style| style.border_color(rgb(color::FOCUSED)))
                    .text_color(rgb(color::BUTTON_TEXT))
                    .cursor_pointer()
                    .on_click(move |_, window, cx| on_action(RichAction::Copy(key), window, cx))
                    .child("Copy");
                let rows = table.row_count();
                let columns = table.column_count();
                let text = match sorted {
                    Some(sorted) => format!("▦ Table · {rows} rows · {columns} columns · {sorted}"),
                    None => format!("▦ Table · {rows} rows · {columns} columns"),
                };
                row.child(text).child(copy).into_any_element()
            }
            Some(Body::Image(image)) => {
                let size = match self.store.image(item.id) {
                    Some(ImageState::Ready { width, height }) => format!(" · {width} × {height}"),
                    _ => String::new(),
                };
                let alt = if image.alt.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", display_line(&image.alt, 120))
                };
                row.child(format!("▣ Image{size}{alt}")).into_any_element()
            }
            Some(Body::Markdown(_)) => row.child("¶ Markdown").into_any_element(),
            Some(Body::Text(_)) => row.child("≡ Text").into_any_element(),
            None => row.child(format!("… {}", display_line(&item.kind, 64))).into_any_element(),
        }
    }

    /// An image: its pixels once decoded, named by its fallback text; meanwhile what is
    /// happening.
    fn image(
        &self,
        item: ItemId,
        fallback: &str,
        top: u64,
        state: Option<ImageState>,
    ) -> AnyElement {
        let place = div().absolute().left_0().top(px(top as f32 * self.row_px));
        match (state, self.images.get(&item)) {
            (Some(ImageState::Ready { width, height }), Some(pixels)) => {
                let (w, h) = self.store.image_size(width, height);
                place
                    .child(
                        identified(item_part_id(item, "image"))
                            .role(Role::Image)
                            .aria_label(fallback.to_owned())
                            .w(px(w))
                            .h(px(h))
                            .child(img(Arc::clone(pixels)).size_full()),
                    )
                    .into_any_element()
            }
            _ => place
                .h(px(self.row_px))
                .text_xs()
                .text_color(rgb(color::MUTED))
                .child(
                    identified(item_part_id(item, "image"))
                        .role(Role::Image)
                        .aria_label(fallback.to_owned())
                        .child("Loading the image…"),
                )
                .into_any_element(),
        }
    }

    /// Rows `rows` of rendered Markdown or text (counted from its first row), each one row
    /// high, starting `top` rows below the block's top.
    fn rows(&self, id: &str, rendered: &Rendered, rows: &Range<u64>, top: u64) -> Vec<AnyElement> {
        let first = usize::try_from(rows.start).unwrap_or(usize::MAX);
        let last = usize::try_from(rows.end).unwrap_or(usize::MAX).min(rendered.rows.len());
        let mut out = Vec::new();
        for n in first..last {
            let row = &rendered.rows[n];
            let text = row.text();
            let mut base = identified(format!("{id}.row.{n}"))
                .absolute()
                .left_0()
                .right_0()
                .top(px((top as usize + n) as f32 * self.row_px))
                .h(px(self.row_px))
                .flex()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap();
            base = match row.kind {
                RowKind::Heading(level) => base
                    .role(Role::Heading)
                    .aria_level(usize::from(level))
                    .aria_label(text)
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(color::HEADING)),
                RowKind::Blank => base,
                RowKind::Text | RowKind::Code | RowKind::Rule | RowKind::Cut => {
                    base.role(Role::Label).aria_value(text)
                }
            };
            let spans: Vec<AnyElement> = row
                .spans
                .iter()
                .enumerate()
                .map(|(s, span)| self.span(id, n, s, span, rendered))
                .collect();
            out.push(base.children(spans).into_any_element());
        }
        out
    }

    /// One span of a row: its style; a link's target shown to assistive technology and opened
    /// only on a click (spec §12.2).
    fn span(
        &self,
        id: &str,
        row: usize,
        index: usize,
        span: &markdown::Span,
        rendered: &Rendered,
    ) -> AnyElement {
        let style = span.style;
        let mut element = div().flex_none().child(span.text.clone());
        if style.strong {
            element = element.font_weight(FontWeight::BOLD);
        }
        if style.emphasis {
            element = element.italic();
        }
        if style.strike {
            element = element.line_through();
        }
        if style.code || style.raw {
            element = element.font(self.font.clone()).text_size(self.font_size);
        }
        if style.raw {
            element = element.text_color(rgb(color::MUTED));
        }
        let target = style.link.and_then(|link| rendered.links.get(link).cloned());
        let Some(target) = target.filter(|target| !target.is_empty()) else {
            return element.into_any_element();
        };
        let on_action = Rc::clone(&self.on_action);
        let shown: SharedString = link_tip(&target).into();
        let tip = shown.clone();
        identified(format!("{id}.link.{row}.{index}"))
            .role(Role::Link)
            .aria_label(span.text.clone())
            .aria_description(shown)
            .tab_index(0)
            .underline()
            .text_color(rgb(color::LINK))
            .cursor_pointer()
            .tooltip(move |_, cx| cx.new(|_| LinkTip(tip.clone())).into())
            .on_click(move |_, window, cx| {
                on_action(RichAction::OpenLink(target.clone()), window, cx);
            })
            .child(element)
            .into_any_element()
    }

    /// A table: its header row and the rows `rows` of its data (counted from the header row),
    /// starting `top` rows below the block's top; the columns that fit, from the one the
    /// keyboard is on backwards.
    fn table(
        &self,
        cell: CellId,
        key: TableKey,
        table: &TableView,
        rows: &Range<u64>,
        top: u64,
    ) -> AnyElement {
        let prefix = table_prefix(key, cell);
        let order = self.store.order_of(key);
        let sort = self.store.sort_of(key);
        let focus_column = self.store.column_of(key).min(table.column_count().saturating_sub(1));
        let focused = self.focused == Some(key);
        let columns = visible_columns(table, focus_column, self.cols as usize);
        let total_rows = table.row_count() as u64 + 1;
        let label = match sort {
            Some(sort) => format!(
                "Table, {} rows, {} columns, {}",
                table.row_count(),
                table.column_count(),
                sort_words(table, sort)
            ),
            None => format!("Table, {} rows, {} columns", table.row_count(), table.column_count()),
        };
        let mut grid = identified(format!("{prefix}.grid"))
            .role(Role::Grid)
            .aria_label(label)
            .aria_row_count(table.row_count() + 1)
            .aria_column_count(table.column_count())
            .aria_description("Left and Right move between columns, Enter sorts, Ctrl+C copies.")
            .tab_index(0)
            .absolute()
            .left_0()
            .right_0()
            .top(px(top as f32 * self.row_px))
            .h(px(total_rows as f32 * self.row_px))
            .font(self.font.clone())
            .text_size(self.font_size)
            .border_l_2()
            .border_color(rgb(if focused { color::FOCUSED } else { color::BORDER }));
        if let Some(handle) = self.focus.get(&key) {
            grid = grid.track_focus(handle);
        }
        let on_action = Rc::clone(&self.on_action);
        grid = grid
            .on_mouse_down(gpui::MouseButton::Left, {
                let on_action = Rc::clone(&on_action);
                move |_, window, cx| on_action(RichAction::Focus(key), window, cx)
            })
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let keystroke = &event.keystroke;
                let control = keystroke.modifiers.control || keystroke.modifiers.platform;
                let action = match keystroke.key.as_str() {
                    "left" => RichAction::MoveColumn { key, step: -1 },
                    "right" => RichAction::MoveColumn { key, step: 1 },
                    "enter" | "space" if !control => RichAction::Sort { key, column: focus_column },
                    "c" if control => RichAction::Copy(key),
                    _ => return,
                };
                on_action(action, window, cx);
                cx.stop_propagation();
            });
        let mut children: Vec<AnyElement> = Vec::new();
        if rows.start == 0 {
            children.push(self.header_row(
                &prefix,
                key,
                table,
                &columns,
                sort,
                focused,
                focus_column,
            ));
        }
        let first = rows.start.max(1);
        for shown in first..rows.end.min(total_rows) {
            let at = usize::try_from(shown - 1).unwrap_or(usize::MAX);
            let source =
                order.as_ref().and_then(|order| order.get(at).copied()).map_or(at, |n| n as usize);
            children.push(self.data_row(&prefix, table, &columns, at, source, shown));
        }
        grid.children(children).into_any_element()
    }

    /// The header row: each visible column's name and sort, a click sorting by it.
    #[allow(clippy::too_many_arguments, reason = "one row of one table")]
    fn header_row(
        &self,
        prefix: &str,
        key: TableKey,
        table: &TableView,
        columns: &[usize],
        sort: Option<Sort>,
        focused: bool,
        focus_column: usize,
    ) -> AnyElement {
        let cells: Vec<AnyElement> = columns
            .iter()
            .map(|column| {
                let column = *column;
                let width = table.width(column);
                let (mark, said) = match sort {
                    Some(Sort { column: at, direction: SortDirection::Ascending })
                        if at == column =>
                    {
                        (" ▲", ", sorted ascending")
                    }
                    Some(Sort { column: at, direction: SortDirection::Descending })
                        if at == column =>
                    {
                        (" ▼", ", sorted descending")
                    }
                    _ => ("", ""),
                };
                let name = table.header_text(column);
                let room = width.saturating_sub(UnicodeWidthStr::width(mark));
                let face = format!("{}{mark}", fit(&name, room));
                let on_action = Rc::clone(&self.on_action);
                let mut header = identified(format!("{prefix}.col.{column}"))
                    .role(Role::ColumnHeader)
                    .aria_label(format!("{name}{said}"))
                    .aria_column_index(column + 1)
                    .flex_none()
                    .w(px((width + 1) as f32 * self.cell_px))
                    .h(px(self.row_px))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_weight(FontWeight::BOLD)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        on_action(RichAction::Sort { key, column }, window, cx);
                    })
                    .child(face);
                if focused && column == focus_column {
                    header = header.bg(rgb(color::COLUMN_BG)).underline();
                }
                header.into_any_element()
            })
            .collect();
        identified(format!("{prefix}.header"))
            .role(Role::Row)
            .aria_row_index(1)
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(self.row_px))
            .flex()
            .bg(rgb(color::HEADER_BG))
            .children(cells)
            .into_any_element()
    }

    /// Data row `at` as shown (`source` in the producer's order), at row `shown` of the grid.
    fn data_row(
        &self,
        prefix: &str,
        table: &TableView,
        columns: &[usize],
        at: usize,
        source: usize,
        shown: u64,
    ) -> AnyElement {
        let cells: Vec<AnyElement> = columns
            .iter()
            .map(|column| {
                let width = table.width(*column);
                let text = table.cell_text(source, *column);
                let mut face = fit(&text, width);
                if table.is_numeric(*column) {
                    let pad = width.saturating_sub(UnicodeWidthStr::width(face.as_str()));
                    face = format!("{}{face}", " ".repeat(pad));
                }
                identified(format!("{prefix}.row.{at}.col.{column}"))
                    .role(Role::Cell)
                    .aria_label(text)
                    .aria_column_index(column + 1)
                    .flex_none()
                    .w(px((width + 1) as f32 * self.cell_px))
                    .h(px(self.row_px))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(face)
                    .into_any_element()
            })
            .collect();
        identified(format!("{prefix}.row.{at}"))
            .role(Role::Row)
            .aria_row_index(at + 2)
            .absolute()
            .left_0()
            .right_0()
            .top(px(shown as f32 * self.row_px))
            .h(px(self.row_px))
            .flex()
            .children(cells)
            .into_any_element()
    }
}

/// How a table is sorted, in words: "sorted by duration_ms, ascending".
fn sort_words(table: &TableView, sort: Sort) -> String {
    let way = match sort.direction {
        SortDirection::Ascending => "ascending",
        SortDirection::Descending => "descending",
    };
    format!("sorted by {}, {way}", display_line(&table.header_text(sort.column), 60))
}

/// The columns of `table` drawn in `cols` terminal columns: from the first one when the one
/// the keyboard is on fits that way, else ending with it.
#[must_use]
pub fn visible_columns(table: &TableView, focus: usize, cols: usize) -> Vec<usize> {
    let count = table.column_count();
    if count == 0 {
        return Vec::new();
    }
    let focus = focus.min(count - 1);
    let width = |column: usize| table.width(column) + 1;
    let mut first = focus;
    let mut used = width(focus);
    while first > 0 && used + width(first - 1) <= cols {
        first -= 1;
        used += width(first);
    }
    if (0..=focus).map(width).sum::<usize>() <= cols {
        first = 0;
    }
    let mut shown = Vec::new();
    let mut used = 0;
    for column in first..count {
        if !shown.is_empty() && used + width(column) > cols {
            break;
        }
        used += width(column);
        shown.push(column);
    }
    shown
}

/// Columns a link's tip takes at most.
const TIP_COLS: usize = 200;

/// A link's target as its tip shows it (spec §12.2): its scheme and host first, whole up to
/// half the tip (a long user part cannot push the host out of sight; a user part shows as
/// `…@`), then the rest of it, cut to fit.
#[must_use]
fn link_tip(target: &str) -> String {
    let (origin, rest) = split_origin(target);
    let origin = display_line(&origin, TIP_COLS / 2);
    let room = TIP_COLS.saturating_sub(UnicodeWidthStr::width(origin.as_str())).max(1);
    let rest = if rest.is_empty() { String::new() } else { display_line(rest, room) };
    origin + &rest
}

/// A target's scheme and host (`https://host`, `mailto:`), and what follows them. The host
/// ends where a browser ends it: at `/`, `\`, `?`, or `#`, after the last `@`.
fn split_origin(target: &str) -> (String, &str) {
    let scheme = target.split_once(':').filter(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let Some((scheme, after)) = scheme else { return (String::new(), target) };
    let Some(authority) = after.strip_prefix("//") else { return (format!("{scheme}:"), after) };
    let end = authority.find(['/', '\\', '?', '#']).unwrap_or(authority.len());
    let (authority, rest) = authority.split_at(end);
    let origin = match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://…@{host}"),
        None => format!("{scheme}://{authority}"),
    };
    (origin, rest)
}

#[cfg(test)]
mod tests {
    use console_crop::table::read_delimited;

    use super::*;

    /// Review: a link's tip shows its scheme and host first, whatever comes before or after
    /// them; the rest is cut.
    #[test]
    fn a_links_tip_shows_its_host_first() {
        assert_eq!(link_tip("https://example.com/a/b?c#d"), "https://example.com/a/b?c#d");
        let user = format!("https://www.bank.example{}@evil.example/x", "a".repeat(300));
        assert_eq!(link_tip(&user), "https://…@evil.example/x");
        assert_eq!(
            split_origin(r"https://evil.example\@bank.example/"),
            ("https://evil.example".to_owned(), r"\@bank.example/"),
            "a browser ends the host at a backslash"
        );
        let long = format!("https://example.com/{}", "p".repeat(500));
        let tip = link_tip(&long);
        assert!(tip.starts_with("https://example.com/ppp") && tip.ends_with('…'), "{tip}");
        assert!(UnicodeWidthStr::width(tip.as_str()) <= TIP_COLS);
        assert_eq!(link_tip("mailto:someone@example.com"), "mailto:someone@example.com");
        assert_eq!(link_tip("file:///C:/data/report.csv"), "file:///C:/data/report.csv");
        assert_eq!(link_tip("notes/today.md"), "notes/today.md");
        assert!(link_tip("https://example.com/\u{202E}txt").contains("⟨U+202E⟩"));
    }

    #[test]
    fn the_columns_shown_follow_the_keyboard() {
        // Three columns of 10 (+1 gap each).
        let table = TableView::from_table(
            read_delimited("aaaaaaaa,bbbbbbbb,cccccccc\n1,2,3\n", ',').unwrap(),
        );
        assert_eq!(visible_columns(&table, 0, 80), vec![0, 1, 2]);
        assert_eq!(visible_columns(&table, 0, 22), vec![0, 1]);
        assert_eq!(visible_columns(&table, 2, 22), vec![1, 2]);
        assert_eq!(visible_columns(&table, 2, 5), vec![2], "one column at least");
    }
}
