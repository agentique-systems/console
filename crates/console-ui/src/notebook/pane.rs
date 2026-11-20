//! The notebook pane: one surface's cells, their output, live screens, and full-screen
//! programs (spec §3.1, §3.2, §3.4, §3.5, §5.4, §7.6, §8.2, §8.5).
//!
//! [`NotebookPane`] draws what its [`NotebookModel`] holds and sends what the model asks for. It
//! owns no process and nothing of the daemon's: dropping it ends nothing (spec §3.10).
//!
//! ```text
//! ┌ pane header: title · kernel · directory ─────────────────────────────┐
//! │ the visible cells, at the offsets the      │ or, while a program uses │
//! │ height index gives (virtualised, §8.2):    │ the alternate screen:    │
//! │   command cell: header, output rows, live  │ its screen, filling the  │
//! │   output / system cell: heading, rows      │ pane (§5.4)              │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! * **Only what is visible is built** (spec §8.2 "Virtualization"): the cells the viewport
//!   shows, plus a margin, and inside a tall cell only its visible output rows.
//! * **Finished output** is painted on the terminal grid in the terminal font, wrapped at the
//!   pane's width (spec §3.8).
//! * **A live screen** is painted at the terminal's size (spec §7.6): in a narrower pane it is
//!   clipped, in a wider one it is letterboxed, and its box shows how large the terminal is.
//! * **The terminal size this pane wants** follows from the pane's size and the terminal font
//!   ([`NotebookPane::terminal_size`]).

use std::cell::Cell as StdCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use console_document_view::OutputRow;
use console_domain::document::{CellKind, SystemNotice};
use console_domain::ids::{CellId, RunId};
use console_domain::kernel::TerminalSize;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, Font, FontWeight, IntoElement, Pixels,
    Render, Role, ScrollEvent, SharedString, Size, Stateful, Task, Window, canvas, div, prelude::*,
    px, rgb,
};

use super::model::{CellView, FrameCell, Geometry, LiveScreen, NotebookModel, px_of, units};
use super::text::{LIVE_TITLE_MAX_COLS, local_time, pane_header};
use crate::cell::{
    CellAction, CellTheme, CommandHeaderModel, Notice, NoticeModel, cell_notice, collapsed_notice,
    command_header_from, display_body, display_cwd, header_content, notice_content,
};
use crate::daemon::{ConnectionMessage, DaemonConnection, DaemonRequest, display_line};
use crate::terminal::{
    CellAttrs, CellMetrics, GridCache, GridOptions, GridRow, GridSnapshot, StyleRun, TerminalTheme,
    default_terminal_font, grid_size_for, screen_snapshot, terminal_grid, wrapped_row,
};

/// Stable identifiers of the pane's elements: GPUI element id, external accessibility id (UI
/// Automation `AutomationId`, spec §8.5) and debug selector for headless tests.
pub mod pane_id {
    /// The pane.
    pub const PANE: &str = "console.pane";
    /// The pane header: surface, kernel, directory.
    pub const HEADER: &str = "console.pane.header";
    /// The region of the cells.
    pub const CELLS: &str = "console.pane.cells";
    /// The region a full-screen program fills (spec §5.4).
    pub const FULL_SCREEN: &str = "console.pane.full-screen";
    /// The text shown while there are no cells to show.
    pub const EMPTY: &str = "console.pane.empty";
}

/// The id of the live screen of `run`.
#[must_use]
pub fn live_screen_id(run: RunId) -> String {
    format!("console.run.{run}.screen")
}

/// The id of the `part`-th stretch of output rows of `cell` in a frame: `0` is the first, and
/// the tail of collapsed output follows its head.
#[must_use]
pub fn output_id(cell: CellId, part: usize) -> String {
    format!("console.cell.{cell}.output.{part}")
}

/// The id of the column one cell is drawn in.
#[must_use]
pub fn cell_id(cell: CellId) -> String {
    format!("console.cell.{cell}")
}

/// Font size of output and live screens, in logical pixels.
const TERMINAL_FONT_SIZE: f32 = 13.;
/// Padding around the cells and around a full-screen program, in logical pixels.
const BODY_PADDING: f32 = 8.;
/// Space above each cell, in logical pixels.
const CELL_GAP: f32 = 8.;
/// Space between a cell's header and its output, in logical pixels.
const HEADER_GAP: f32 = 4.;
/// What a header's frame adds to its rows: borders and padding (`cell::header`), in logical
/// pixels.
const HEADER_FRAME: f32 = 14.;
/// How far beyond the viewport cells are built, in viewport heights (spec §8.2).
const OVERDRAW_VIEWPORTS: u64 = 1;

/// Colours of the pane that are not the cells' (the shell's palette, `root.rs`).
mod color {
    pub const BORDER: u32 = 0x45475a;
    /// Behind a live screen that is narrower than its region: the letterbox.
    pub const LETTERBOX: u32 = 0x11111b;
    pub const MUTED: u32 = 0xa6adc8;
}

/// What the last frame of the pane showed, for tests and diagnostics: the same strings a
/// screen reader is given.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneText {
    /// The pane header.
    pub header: String,
    /// The accessible label of the header or heading of every cell that was built, in
    /// document order.
    pub cells: Vec<String>,
    /// The run whose program filled the pane.
    pub full_screen: Option<RunId>,
    /// The text shown instead of cells, if any.
    pub empty: Option<String>,
}

/// The pane that shows one notebook surface (spec §3.2).
pub struct NotebookPane {
    model: NotebookModel,
    /// Where requests for the open connection go; `None` while disconnected.
    requests: Option<async_channel::Sender<DaemonRequest>>,
    theme: CellTheme,
    terminal_theme: Arc<TerminalTheme>,
    font: Font,
    font_size: Pixels,
    /// The height of a row of text in the last frame, in logical pixels.
    row_px: f32,
    /// The shaping cache of each grid region shown in the last frame, by element id.
    grids: HashMap<SharedString, GridCache>,
    /// Snapshots of live screens, by run and rows shown, with the screen's revision.
    screens: HashMap<(RunId, usize), (u64, Arc<GridSnapshot>)>,
    /// The size of the pane's body, measured when it is painted.
    body: Rc<StdCell<Option<Size<Pixels>>>>,
    terminal_size: Option<TerminalSize>,
    shown: PaneText,
    renders: u64,
    /// Receives what the connection says. Dropping it stops listening.
    _messages: Option<Task<()>>,
}

impl NotebookPane {
    /// A pane that shows what `connection` says; without one, the pane stays empty.
    #[must_use]
    pub fn new(connection: Option<Entity<DaemonConnection>>, cx: &mut Context<Self>) -> Self {
        let messages =
            connection.and_then(|connection| connection.update(cx, |c, _| c.take_messages()));
        let listener = messages.map(|messages| {
            cx.spawn(async move |this, cx| {
                while let Ok(message) = messages.recv().await {
                    if this.update(cx, |pane, cx| pane.receive(message, cx)).is_err() {
                        // The pane is gone; so is the reason to listen.
                        break;
                    }
                }
            })
        });
        Self {
            model: NotebookModel::new(),
            requests: None,
            theme: CellTheme::dark(),
            terminal_theme: Arc::new(TerminalTheme::dark()),
            font: default_terminal_font(cx),
            font_size: px(TERMINAL_FONT_SIZE),
            row_px: 16.,
            grids: HashMap::new(),
            screens: HashMap::new(),
            body: Rc::new(StdCell::new(None)),
            terminal_size: None,
            shown: PaneText::default(),
            renders: 0,
            _messages: listener,
        }
    }

    /// The notebook the pane shows.
    #[must_use]
    pub fn model(&self) -> &NotebookModel {
        &self.model
    }

    /// What the last frame showed.
    #[must_use]
    pub fn shown(&self) -> &PaneText {
        &self.shown
    }

    /// How many frames of the pane have been rendered (spec §1.5 M-09).
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.renders
    }

    /// The terminal size that fits this pane in the terminal font (spec §7.6: what this window
    /// asks for when it is the size authority), once the pane has been laid out.
    #[must_use]
    pub fn terminal_size(&self) -> Option<TerminalSize> {
        self.terminal_size
    }

    fn receive(&mut self, message: ConnectionMessage, cx: &mut Context<Self>) {
        match message {
            ConnectionMessage::Connected { instance, requests } => {
                self.model.connected(instance);
                self.requests = Some(requests);
            }
            ConnectionMessage::Event(event) => {
                let requests = self.model.apply(*event);
                self.send(requests);
            }
            ConnectionMessage::Disconnected => {
                self.model.disconnected();
                self.requests = None;
            }
        }
        cx.notify();
    }

    fn send(&self, requests: Vec<DaemonRequest>) {
        let Some(sender) = &self.requests else { return };
        for request in requests {
            if let Err(error) = sender.try_send(request) {
                tracing::debug!(%error, "a request could not be queued for the daemon");
            }
        }
    }

    fn on_cell_action(&mut self, cell: CellId, action: CellAction, cx: &mut Context<Self>) {
        let document = self.model.document();
        let command = document.and_then(|d| d.cell(cell)).and_then(|cell| match &cell.kind {
            CellKind::Command(command) => Some((cell.revision, command)),
            _ => None,
        });
        let latest = command.and_then(|(_, command)| {
            command.runs.last().and_then(|run| document.and_then(|d| d.run(*run)))
        });
        let mut requests = Vec::new();
        match action {
            CellAction::ToggleCollapse => self.model.toggle_collapsed(cell),
            CellAction::CopyCommand => {
                if let Some((_, command)) = command {
                    cx.write_to_clipboard(ClipboardItem::new_string(command.text.clone()));
                }
            }
            CellAction::RunAgain => {
                if let (Some((revision, _)), Some(document)) = (command, document) {
                    requests.push(DaemonRequest::RunAgain {
                        document: document.id(),
                        cell,
                        revision,
                    });
                }
            }
            CellAction::Interrupt => {
                if let (Some(run), Some(document)) =
                    (latest.filter(|run| run.status == RunStatus::Running), document)
                {
                    requests
                        .push(DaemonRequest::Interrupt { document: document.id(), run: run.id });
                }
            }
        }
        self.send(requests);
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(self.row_px));
        // A wheel turned down gives a negative delta; the document moves up.
        let down = -f32::from(delta.y);
        let magnitude = i64::try_from(units(down.abs())).unwrap_or(i64::MAX);
        let amount = if down < 0. { -magnitude } else { magnitude };
        if amount != 0 {
            self.model.scroll_by(amount);
            cx.notify();
        }
    }

    /// Lays the pane out for its measured size and the terminal font.
    fn update_layout(&mut self, metrics: &CellMetrics) {
        self.row_px = f32::from(metrics.line_height);
        let Some(body) = self.body.get() else { return };
        let padding = px(2. * BODY_PADDING);
        let inner = Size {
            width: (body.width - padding).max(px(0.)),
            height: (body.height - padding).max(px(0.)),
        };
        let (cols, rows) = grid_size_for(inner, metrics);
        self.terminal_size = Some(TerminalSize::clamped(u32::from(cols), u32::from(rows)));
        let cell_width = f32::from(metrics.cell_width);
        self.model.set_geometry(Geometry {
            cols: u32::from(cols),
            row_height: units(self.row_px),
            cell_chrome: units(self.row_px + HEADER_FRAME + HEADER_GAP + CELL_GAP),
            metrics: (u64::from(cell_width.to_bits()) << 32) | u64::from(self.row_px.to_bits()),
        });
        self.model.set_viewport_height(units(f32::from(body.height)));
    }
}

impl Render for NotebookPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let metrics = CellMetrics::measure(&self.font, self.font_size, window);
        self.update_layout(&metrics);
        let now = Timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
        );

        let title = self.model.placement().map(|placement| placement.surface.title.as_str());
        let header = pane_header(title, self.model.kernel());
        let view = cx.weak_entity();
        let on_action = move |cell: CellId, action: CellAction, _: &mut Window, cx: &mut App| {
            // The pane may be gone when a click arrives; then there is nothing to do.
            view.update(cx, |pane, cx| pane.on_cell_action(cell, action, cx)).ok();
        };

        let full_screen = self.model.full_screen_run();
        // The frame: visible cells, their output rows, and the lines to fetch (spec §8.2).
        let overdraw = self
            .body
            .get()
            .map_or(0, |body| units(f32::from(body.height)).saturating_mul(OVERDRAW_VIEWPORTS));
        let frame =
            if full_screen.is_none() { self.model.frame(overdraw) } else { Default::default() };
        self.send(frame.requests);
        let outputs: Vec<Vec<OutputRow>> = frame
            .cells
            .iter()
            .map(|cell| self.model.output_rows(cell.id, cell.output_rows.clone()))
            .collect();

        let mut shown = PaneText { header: header.clone(), ..PaneText::default() };
        let mut painter = Painter {
            model: &self.model,
            theme: &self.theme,
            terminal_theme: &self.terminal_theme,
            font: &self.font,
            font_size: self.font_size,
            metrics,
            row_px: self.row_px,
            cols: self.model.geometry().cols,
            revision: self.renders,
            grids: &mut self.grids,
            screens: &mut self.screens,
            used_grids: HashSet::new(),
            used_screens: HashSet::new(),
            shown: &mut shown,
        };
        let body = match full_screen {
            Some(run) => painter.full_screen(run),
            None => {
                let cells: Vec<AnyElement> = frame
                    .cells
                    .iter()
                    .zip(outputs)
                    .map(|(cell, rows)| painter.cell(cell, rows, now, &on_action))
                    .collect();
                painter.cells_region(cells)
            }
        };
        let (used_grids, used_screens) = (painter.used_grids, painter.used_screens);
        self.grids.retain(|id, _| used_grids.contains(id));
        self.screens.retain(|key, _| used_screens.contains(key));
        self.shown = shown;

        let measured = Rc::clone(&self.body);
        let pane = cx.weak_entity();
        let measure = canvas(
            move |bounds, _window, cx| {
                if measured.get() != Some(bounds.size) {
                    measured.set(Some(bounds.size));
                    // A new size changes the layout and the terminal size this pane wants. A
                    // view cannot be invalidated while the window draws, so the pane is told
                    // after the frame.
                    cx.defer(move |cx| {
                        pane.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let body = div()
            .id("console.pane.body")
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .on_scroll(
                cx.listener(|pane, event: &ScrollEvent, _window, cx| pane.on_scroll(event, cx)),
            )
            .child(measure)
            .child(body);

        identified(pane_id::PANE)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(pane_header_element(&header))
            .child(body)
    }
}

/// An element with one stable name for GPUI, assistive technology and tests.
fn identified(id: &'static str) -> Stateful<Div> {
    div().id(id).accessibility_id(id).debug_selector(|| id.to_owned())
}

/// The pane header: a heading named by its text (spec §3.1, §8.5).
fn pane_header_element(text: &str) -> Stateful<Div> {
    identified(pane_id::HEADER)
        .role(Role::Heading)
        .aria_level(2)
        .aria_label(text.to_owned())
        .flex_none()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(rgb(color::BORDER))
        .font_weight(FontWeight::BOLD)
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.to_owned())
}

/// Builds the elements of one frame; borrows what the pane holds.
struct Painter<'a> {
    model: &'a NotebookModel,
    theme: &'a CellTheme,
    terminal_theme: &'a Arc<TerminalTheme>,
    font: &'a Font,
    font_size: Pixels,
    metrics: CellMetrics,
    row_px: f32,
    cols: u32,
    /// Changes every frame: the accessibility text of an output region is built again.
    revision: u64,
    grids: &'a mut HashMap<SharedString, GridCache>,
    screens: &'a mut HashMap<(RunId, usize), (u64, Arc<GridSnapshot>)>,
    used_grids: HashSet<SharedString>,
    used_screens: HashSet<(RunId, usize)>,
    shown: &'a mut PaneText,
}

impl Painter<'_> {
    /// The region of the cells, each at its offset; or the text shown instead of cells.
    fn cells_region(&mut self, cells: Vec<AnyElement>) -> AnyElement {
        let region = identified(pane_id::CELLS)
            .role(Role::Group)
            .aria_label("Cells")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .line_height(px(self.row_px));
        if cells.is_empty() {
            let text = if self.model.document().is_some() {
                "No cells yet."
            } else if self.model.placement().is_some() {
                "Loading the notebook…"
            } else {
                "Waiting for the daemon…"
            };
            self.shown.empty = Some(text.to_owned());
            return region.p(px(BODY_PADDING)).child(empty_text(text)).into_any_element();
        }
        region.children(cells).into_any_element()
    }

    /// One visible cell, at its offset, as high as the height index says.
    fn cell<F>(
        &mut self,
        frame: &FrameCell,
        rows: Vec<OutputRow>,
        now: Timestamp,
        on_action: &F,
    ) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let model = self.model;
        let heading_px = px_of(frame.chrome as i64) - CELL_GAP - HEADER_GAP;
        let heading = match model.cell_view(frame.id) {
            Some(CellView::Command { cell, command, run, .. }) => {
                let header = CommandHeaderModel {
                    cell: cell.id,
                    text: command.text.clone(),
                    run: run.cloned(),
                    earlier_runs: command.runs.len().saturating_sub(1),
                    exec_env: model.exec_env(),
                    now,
                    collapsed: model.is_collapsed(cell.id),
                    can_run: model.can_run(),
                };
                let content = header_content(&header);
                self.shown.cells.push(content.label.clone());
                command_header_from(cell.id, Arc::new(content), self.theme, on_action.clone())
                    .into_any_element()
            }
            Some(CellView::BackgroundOutput { cell, output }) => {
                let notice = Notice::BackgroundOutput { at: local_time(output.started_at) };
                self.notice(cell.id, notice, on_action)
            }
            Some(CellView::System { cell, notice }) => {
                let notice = match notice {
                    SystemNotice::KernelRestarted { .. } => Notice::KernelRestarted,
                    SystemNotice::SessionEnded { reason, .. } => Notice::SessionEnded(*reason),
                    SystemNotice::StartupOutput(_) => Notice::StartupOutput,
                };
                self.notice(cell.id, notice, on_action)
            }
            Some(CellView::Markdown { source, .. }) => self.markdown(source),
            None => div().into_any_element(),
        };

        let id = frame.id;
        let mut column = div()
            .debug_selector(move || cell_id(id))
            .absolute()
            .top(px(px_of(frame.top)))
            .left(px(BODY_PADDING))
            .right(px(BODY_PADDING))
            .h(px(px_of(i64::try_from(frame.height).unwrap_or(i64::MAX))))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .top(px(CELL_GAP))
                    .left_0()
                    .right_0()
                    .h(px(heading_px.max(0.)))
                    .overflow_hidden()
                    .child(heading),
            );
        column = column.children(self.output(frame, rows, on_action));
        if let (Some(live_top), Some(CellView::Command { run: Some(run), live: Some(live), .. })) =
            (frame.live_top, model.cell_view(frame.id))
        {
            column = column.child(
                div()
                    .absolute()
                    .top(px(px_of(i64::try_from(live_top).unwrap_or(i64::MAX))))
                    .left_0()
                    .right_0()
                    .child(self.live(run.id, live, false)),
            );
        }
        column.into_any_element()
    }

    fn notice<F>(&mut self, cell: CellId, notice: Notice, on_action: &F) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let lines = self.model.output_of(cell).map_or(0, |(_, size)| size.lines - size.first_line);
        let model = NoticeModel { cell, notice, lines, collapsed: self.model.is_collapsed(cell) };
        self.shown.cells.push(notice_content(&model).label);
        cell_notice(&model, self.theme, on_action.clone()).into_any_element()
    }

    fn markdown(&mut self, source: &str) -> AnyElement {
        const MAX_LINES: usize = 200;
        const MAX_COLS: usize = 200;
        let text = display_body(source, MAX_LINES, MAX_COLS);
        self.shown.cells.push(format!("note: {}", text.lines.first().cloned().unwrap_or_default()));
        div()
            .px_2()
            .children(text.lines.iter().map(|line| {
                div().overflow_hidden().child(if line.is_empty() {
                    " ".to_owned()
                } else {
                    line.clone()
                })
            }))
            .children(text.hidden_lines_note().map(|note| div().text_xs().child(note)))
            .into_any_element()
    }

    /// The visible output rows of a cell, at their rows: stretches of text on the grid, and
    /// the "show all" control where collapsed output hides lines (spec §3.4).
    fn output<F>(
        &mut self,
        frame: &FrameCell,
        rows: Vec<OutputRow>,
        on_action: &F,
    ) -> Vec<AnyElement>
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let mut parts = Vec::new();
        let mut stretch: Vec<GridRow> = Vec::new();
        let mut stretch_start = frame.output_rows.start;
        // The number of the next stretch of rows: its element id.
        let mut part = 0;
        let first = frame.output_rows.start;
        for (index, row) in (first..).zip(rows) {
            match row {
                OutputRow::Text { line, span } => stretch.push(wrapped_row(&line.row(&span))),
                OutputRow::Pending => stretch.push(GridRow::default()),
                OutputRow::Removed => stretch.push(removed_row()),
                OutputRow::Cleared => stretch.push(cleared_row()),
                OutputRow::Hidden { lines } => {
                    let rows = std::mem::take(&mut stretch);
                    if let Some(element) = self.stretch(frame, stretch_start, rows, part) {
                        parts.push(element);
                        part += 1;
                    }
                    let notice = collapsed_notice(frame.id, lines, self.theme, on_action.clone())
                        .into_any_element();
                    parts.push(
                        div()
                            .absolute()
                            .top(px(self.row_top(frame, index)))
                            .left_0()
                            .right_0()
                            .h(px(self.row_px))
                            .overflow_hidden()
                            .child(notice)
                            .into_any_element(),
                    );
                    stretch_start = index + 1;
                }
            }
        }
        parts.extend(self.stretch(frame, stretch_start, stretch, part));
        parts
    }

    /// Where output row `index` of a cell starts, from the cell's top edge, in logical pixels.
    fn row_top(&self, frame: &FrameCell, index: u64) -> f32 {
        px_of(i64::try_from(frame.chrome).unwrap_or(i64::MAX)) + self.row_px * index as f32
    }

    /// One stretch of output rows on the grid, at its first row; `None` when it is empty.
    fn stretch(
        &mut self,
        frame: &FrameCell,
        start: u64,
        rows: Vec<GridRow>,
        part: usize,
    ) -> Option<AnyElement> {
        if rows.is_empty() {
            return None;
        }
        let snapshot = GridSnapshot {
            cols: u16::try_from(self.cols.max(1)).unwrap_or(u16::MAX),
            rows,
            cursor: None,
            revision: self.revision,
        };
        let grid = self.grid(output_id(frame.id, part), "Output", Arc::new(snapshot));
        Some(
            div()
                .absolute()
                .top(px(self.row_top(frame, start)))
                .left_0()
                .right_0()
                .child(grid)
                .into_any_element(),
        )
    }

    /// The live screen of `run` (spec §3.5): the rows in use inside the document, or the whole
    /// screen when the program fills the pane. The box has the terminal's size: clipped in a
    /// narrower region, letterboxed in a wider one (spec §7.6).
    fn live(&mut self, run: RunId, live: &LiveScreen, full_screen: bool) -> AnyElement {
        let screen = &live.screen;
        let rows = if full_screen { screen.rows().len() } else { live.rows() as usize };
        let key = (run, rows);
        self.used_screens.insert(key);
        let snapshot = match self.screens.get(&key) {
            Some((revision, snapshot)) if *revision == live.revision => Arc::clone(snapshot),
            _ => {
                let snapshot = Arc::new(screen_snapshot(screen, rows, false, live.revision));
                self.screens.insert(key, (live.revision, Arc::clone(&snapshot)));
                snapshot
            }
        };
        let size = screen.size();
        let width = self.metrics.cell_width * usize::from(size.cols());
        let height = self.metrics.line_height * rows;
        let label = if full_screen { "Full-screen program" } else { "Live terminal" };
        let grid = self.grid(live_screen_id(run), label, snapshot);

        let mut caption = Vec::new();
        if !screen.title().is_empty() {
            caption.push(display_line(screen.title(), LIVE_TITLE_MAX_COLS));
        }
        if let Some(cwd) = screen.cwd() {
            caption.push(display_cwd(cwd, LIVE_TITLE_MAX_COLS));
        }
        // Inside the document the caption would take a row the height index does not count:
        // it is shown only when the program fills the pane.
        let caption = (full_screen && !caption.is_empty()).then(|| {
            div()
                .text_xs()
                .text_color(rgb(color::MUTED))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(caption.join(" · "))
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(caption)
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .bg(rgb(color::LETTERBOX))
                    .child(div().w(width).h(height).bg(self.terminal_theme.background).child(grid)),
            )
            .into_any_element()
    }

    /// The program on the alternate screen, filling the pane (spec §3.5, §5.4).
    fn full_screen(&mut self, run: RunId) -> AnyElement {
        self.shown.full_screen = Some(run);
        let model = self.model;
        let content = model.screen(run).map(|live| self.live(run, live, true));
        identified(pane_id::FULL_SCREEN)
            .role(Role::Group)
            .aria_label("Full-screen program")
            .flex_1()
            .min_h_0()
            .p(px(BODY_PADDING))
            .overflow_hidden()
            .children(content)
            .into_any_element()
    }

    /// A grid element with its own shaping cache, kept while the region is shown. Its id is
    /// also the debug selector of the box around it, for headless tests.
    fn grid(&mut self, id: String, label: &'static str, snapshot: Arc<GridSnapshot>) -> AnyElement {
        let selector = id.clone();
        let id = SharedString::from(id);
        self.used_grids.insert(id.clone());
        let cache = self.grids.entry(id.clone()).or_default().clone();
        let grid = terminal_grid(
            snapshot,
            Arc::clone(self.terminal_theme),
            GridOptions {
                id,
                label: label.into(),
                font: self.font.clone(),
                font_size: self.font_size,
                metrics: self.metrics,
                first_row: 0,
                cache,
            },
        );
        div().w_full().debug_selector(move || selector).child(grid).into_any_element()
    }
}

/// The row that stands for output removed by retention or a clear (spec §10.3: "earlier
/// output removed").
fn removed_row() -> GridRow {
    const TEXT: &str = "earlier output removed";
    let dim = CellAttrs { dim: true, italic: true, ..CellAttrs::default() };
    GridRow {
        text: TEXT.to_owned(),
        runs: vec![StyleRun { cells: TEXT.len() as u16, attrs: dim, ..StyleRun::default() }],
        soft_wrapped: false,
    }
}

/// The separator row of a "cleared here" marker (spec §5.3): the program erased the display or
/// the scrollback at this point of its output.
fn cleared_row() -> GridRow {
    const TEXT: &str = "── cleared here ──";
    let dim = CellAttrs { dim: true, ..CellAttrs::default() };
    let cells = u16::try_from(TEXT.chars().count()).unwrap_or(u16::MAX);
    GridRow {
        text: TEXT.to_owned(),
        runs: vec![StyleRun { cells, attrs: dim, ..StyleRun::default() }],
        soft_wrapped: false,
    }
}

/// The text shown instead of cells.
fn empty_text(text: &'static str) -> Stateful<Div> {
    identified(pane_id::EMPTY)
        .role(Role::Label)
        .aria_value(text)
        .text_color(rgb(color::MUTED))
        .child(text)
}
