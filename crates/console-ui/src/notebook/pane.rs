//! The notebook pane: one surface's cells, their output, live screens, and full-screen
//! programs (spec §3.1, §3.2, §3.4, §3.5, §5.4, §7.6, §8.2, §8.5).
//!
//! [`NotebookPane`] draws what its [`NotebookModel`] holds and sends what the model asks for. It
//! owns no process and nothing of the daemon's: dropping it ends nothing (spec §3.10).
//!
//! ```text
//! ┌ pane header: title · kernel · directory ─────────────────────────────┐
//! │ cells, in document order (scrolls)        │ or, while a program uses  │
//! │   command cell: header, output, live grid │ the alternate screen: its │
//! │   output / system cell: heading, output   │ screen, filling the pane  │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! * **Finished output** is painted on the terminal grid in the terminal font, from fetched
//!   lines (spec §3.8, §7.4 kind 2).
//! * **A live screen** is painted at the terminal's size (spec §7.6): in a narrower pane it is
//!   clipped, in a wider one it is letterboxed, and its box shows how large the terminal is.
//! * **The terminal size this pane wants** follows from the pane's size and the terminal font
//!   ([`NotebookPane::terminal_size`]).

use std::cell::Cell as StdCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use console_domain::document::{Cell, CellKind, CommandCell, SystemNotice};
use console_domain::ids::{CellId, RunId};
use console_domain::kernel::TerminalSize;
use console_domain::output::OutputSource;
use console_domain::run::{Run, RunStatus};
use console_domain::time::Timestamp;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, Font, FontWeight, IntoElement, Pixels,
    Render, Role, ScrollHandle, SharedString, Size, Stateful, Task, Window, canvas, div,
    prelude::*, px, rgb,
};

use super::model::{CellView, LiveScreen, NotebookModel, OutputView};
use super::text::{LIVE_TITLE_MAX_COLS, local_time, pane_header};
use crate::cell::{
    CellAction, CellTheme, CommandHeaderModel, Notice, NoticeModel, cell_notice, collapsed_notice,
    command_header_from, display_body, display_cwd, format_lines, header_content,
};
use crate::daemon::{ConnectionMessage, DaemonConnection, DaemonRequest, display_line};
use crate::terminal::{
    CellMetrics, GridCache, GridOptions, GridSnapshot, TerminalTheme, default_terminal_font,
    grid_row, grid_size_for, screen_snapshot, terminal_grid, used_rows,
};

/// Stable identifiers of the pane's elements: GPUI element id, external accessibility id (UI
/// Automation `AutomationId`, spec §8.5) and debug selector for headless tests.
pub mod pane_id {
    /// The pane.
    pub const PANE: &str = "console.pane";
    /// The pane header: surface, kernel, directory.
    pub const HEADER: &str = "console.pane.header";
    /// The scrolling list of cells.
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

/// The id of a part of the output of `cell`: `head`, `tail` or `lines`.
#[must_use]
pub fn output_id(cell: CellId, part: &str) -> String {
    format!("console.cell.{cell}.output.{part}")
}

/// Font size of output and live screens, in logical pixels.
const TERMINAL_FONT_SIZE: f32 = 13.;
/// Padding around the cells and around a full-screen program, in logical pixels.
const BODY_PADDING: f32 = 8.;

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
    /// The accessible label of every cell's header or heading, in document order.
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
    /// The shaping cache of each grid region shown in the last frame, by element id.
    grids: HashMap<SharedString, GridCache>,
    /// Snapshots of output ranges and live screens, by what they show and its revision.
    snapshots: HashMap<SnapshotKey, (u64, Arc<GridSnapshot>)>,
    scroll: ScrollHandle,
    /// The size of the pane's body, measured when it is painted.
    body: Rc<StdCell<Option<Size<Pixels>>>>,
    terminal_size: Option<TerminalSize>,
    shown: PaneText,
    renders: u64,
    /// Receives what the connection says. Dropping it stops listening.
    _messages: Option<Task<()>>,
}

/// What a cached grid snapshot shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SnapshotKey {
    /// Lines `start..end` of a stream.
    Lines(OutputSource, u64, u64),
    /// The first `rows` rows of a live screen.
    Screen(RunId, usize),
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
            grids: HashMap::new(),
            snapshots: HashMap::new(),
            scroll: ScrollHandle::new(),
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
        let at_bottom = self.at_bottom();
        match message {
            ConnectionMessage::Connected { instance, requests } => {
                self.model.connected(instance);
                self.requests = Some(requests);
            }
            ConnectionMessage::Event(event) => {
                let requests = self.model.apply(event);
                self.send(requests);
            }
            ConnectionMessage::Disconnected => {
                self.model.disconnected();
                self.requests = None;
            }
        }
        // Follow new output while the view is at its end (spec §8.2 "Follow mode").
        if at_bottom {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Whether the cells are scrolled to their end, as far as the last layout knows.
    fn at_bottom(&self) -> bool {
        let max = self.scroll.max_offset().y;
        self.scroll.offset().y <= -max + px(1.)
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
            CellAction::ToggleCollapse => requests = self.model.toggle_collapsed(cell),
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

    /// Works out the terminal size from the body's last measured size.
    fn update_terminal_size(&mut self, metrics: &CellMetrics) {
        let Some(body) = self.body.get() else { return };
        let padding = px(2. * BODY_PADDING);
        let inner = Size {
            width: (body.width - padding).max(px(0.)),
            height: (body.height - padding).max(px(0.)),
        };
        let (cols, rows) = grid_size_for(inner, metrics);
        self.terminal_size = Some(TerminalSize::clamped(u32::from(cols), u32::from(rows)));
    }
}

impl Render for NotebookPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let metrics = CellMetrics::measure(&self.font, self.font_size, window);
        self.update_terminal_size(&metrics);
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

        let mut shown = PaneText { header: header.clone(), ..PaneText::default() };
        let mut painter = Painter {
            model: &self.model,
            theme: &self.theme,
            terminal_theme: &self.terminal_theme,
            font: &self.font,
            font_size: self.font_size,
            metrics,
            grids: &mut self.grids,
            snapshots: &mut self.snapshots,
            used_grids: HashSet::new(),
            used_snapshots: HashSet::new(),
            shown: &mut shown,
        };
        let body = match self.model.full_screen_run() {
            Some(run) => painter.full_screen(run),
            None => painter.cells(&self.scroll, now, &on_action),
        };
        let (used_grids, used_snapshots) = (painter.used_grids, painter.used_snapshots);
        self.grids.retain(|id, _| used_grids.contains(id));
        self.snapshots.retain(|key, _| used_snapshots.contains(key));
        self.shown = shown;

        let measured = Rc::clone(&self.body);
        let pane = cx.weak_entity();
        let measure = canvas(
            move |bounds, _window, cx| {
                if measured.get() != Some(bounds.size) {
                    measured.set(Some(bounds.size));
                    // A new size changes the terminal size this pane wants. A view cannot be
                    // invalidated while the window draws, so the pane is told after the frame.
                    cx.defer(move |cx| {
                        pane.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        identified(pane_id::PANE)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(pane_header_element(&header))
            .child(div().relative().flex_1().min_h_0().flex().flex_col().child(measure).child(body))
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
    grids: &'a mut HashMap<SharedString, GridCache>,
    snapshots: &'a mut HashMap<SnapshotKey, (u64, Arc<GridSnapshot>)>,
    used_grids: HashSet<SharedString>,
    used_snapshots: HashSet<SnapshotKey>,
    shown: &'a mut PaneText,
}

impl Painter<'_> {
    /// The cells in document order, in a scrolling column.
    fn cells<F>(&mut self, scroll: &ScrollHandle, now: Timestamp, on_action: &F) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let model = self.model;
        let views: Vec<CellView<'_>> = model.cells().collect();
        let column = identified(pane_id::CELLS)
            .role(Role::Group)
            .aria_label("Cells")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(scroll)
            .flex()
            .flex_col()
            .gap_2()
            .p(px(BODY_PADDING));
        if views.is_empty() {
            let text = if self.model.document().is_some() {
                "No cells yet."
            } else if self.model.placement().is_some() {
                "Loading the notebook…"
            } else {
                "Waiting for the daemon…"
            };
            self.shown.empty = Some(text.to_owned());
            return column.child(empty_text(text)).into_any_element();
        }
        let elements: Vec<AnyElement> =
            views.into_iter().map(|view| self.cell(view, now, on_action)).collect();
        column.children(elements).into_any_element()
    }

    fn cell<F>(&mut self, view: CellView<'_>, now: Timestamp, on_action: &F) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        match view {
            CellView::Command { cell, command, run, output, live } => {
                self.command_cell(cell, command, run, output, live, now, on_action)
            }
            CellView::BackgroundOutput { cell, output, lines } => {
                let notice = Notice::BackgroundOutput { at: local_time(output.started_at) };
                self.notice_cell(cell, notice, Some(lines), on_action)
            }
            CellView::System { cell, notice, lines } => {
                let notice = match notice {
                    SystemNotice::KernelRestarted { .. } => Notice::KernelRestarted,
                    SystemNotice::SessionEnded { reason, .. } => Notice::SessionEnded(*reason),
                    SystemNotice::StartupOutput(_) => Notice::StartupOutput,
                };
                self.notice_cell(cell, notice, lines, on_action)
            }
            CellView::Markdown { cell, source } => self.markdown_cell(cell, source),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn command_cell<F>(
        &mut self,
        cell: &Cell,
        command: &CommandCell,
        run: Option<&Run>,
        output: Option<OutputView>,
        live: Option<&LiveScreen>,
        now: Timestamp,
        on_action: &F,
    ) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let header = CommandHeaderModel {
            cell: cell.id,
            text: command.text.clone(),
            run: run.cloned(),
            earlier_runs: command.runs.len().saturating_sub(1),
            exec_env: self.model.exec_env(),
            now,
            collapsed: output.as_ref().is_some_and(|output| output.collapsed),
            can_run: self.model.can_run(),
        };
        let content = header_content(&header);
        self.shown.cells.push(content.label.clone());
        let mut column = cell_column(cell.id).child(command_header_from(
            cell.id,
            Arc::new(content),
            self.theme,
            on_action.clone(),
        ));
        if let Some(output) = &output {
            column = column.children(self.output(cell.id, output, on_action));
        }
        if let (Some(live), Some(run)) = (live, run) {
            column = column.child(self.live(run.id, live, false));
        }
        column.into_any_element()
    }

    fn notice_cell<F>(
        &mut self,
        cell: &Cell,
        notice: Notice,
        lines: Option<OutputView>,
        on_action: &F,
    ) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let model = NoticeModel {
            cell: cell.id,
            notice,
            lines: lines.as_ref().map_or(0, |lines| lines.kept.end - lines.kept.start),
            collapsed: lines.as_ref().is_some_and(|lines| lines.collapsed),
        };
        self.shown.cells.push(crate::cell::notice_content(&model).label);
        let mut column =
            cell_column(cell.id).child(cell_notice(&model, self.theme, on_action.clone()));
        if let Some(lines) = &lines {
            column = column.children(self.output(cell.id, lines, on_action));
        }
        column.into_any_element()
    }

    fn markdown_cell(&mut self, cell: &Cell, source: &str) -> AnyElement {
        const MAX_LINES: usize = 200;
        const MAX_COLS: usize = 200;
        let text = display_body(source, MAX_LINES, MAX_COLS);
        self.shown.cells.push(format!("note: {}", text.lines.first().cloned().unwrap_or_default()));
        cell_column(cell.id)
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

    /// The shown lines of an output: one grid per range, with the collapsed notice between the
    /// head and the tail, and a note for expanded lines that are not shown.
    fn output<F>(&mut self, cell: CellId, output: &OutputView, on_action: &F) -> Vec<AnyElement>
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let mut parts = Vec::new();
        match &output.preview {
            Some(preview) => {
                parts.extend(self.lines(cell, "head", output.source, preview.head.clone()));
                parts.push(
                    collapsed_notice(cell, preview.hidden_lines(), self.theme, on_action.clone())
                        .into_any_element(),
                );
                parts.extend(self.lines(cell, "tail", output.source, preview.tail.clone()));
            }
            None => {
                let earlier =
                    output.shown.first().map_or(0, |shown| shown.start - output.kept.start);
                if earlier > 0 {
                    let note = format!("{} earlier not shown", format_lines(earlier));
                    parts.push(
                        div()
                            .text_xs()
                            .text_color(rgb(color::MUTED))
                            .child(note)
                            .into_any_element(),
                    );
                }
                for range in &output.shown {
                    parts.extend(self.lines(cell, "lines", output.source, range.clone()));
                }
            }
        }
        parts
    }

    /// The fetched lines `range` of `source` on the grid; `None` before the first has arrived.
    fn lines(
        &mut self,
        cell: CellId,
        part: &str,
        source: OutputSource,
        range: Range<u64>,
    ) -> Option<AnyElement> {
        let key = SnapshotKey::Lines(source, range.start, range.end);
        let revision = self.model.line_revision(source);
        let model = self.model;
        let snapshot = self.snapshot(key, revision, || {
            let lines: Vec<_> = model.lines(source, range).collect();
            let cols = lines
                .iter()
                .map(|line| line.cells)
                .max()
                .unwrap_or(1)
                .clamp(1, u32::from(u16::MAX));
            GridSnapshot {
                cols: u16::try_from(cols).unwrap_or(u16::MAX),
                rows: lines.iter().map(|line| grid_row(&line.text, line.continues)).collect(),
                cursor: None,
                revision,
            }
        });
        if snapshot.rows.is_empty() {
            return None;
        }
        Some(self.grid(output_id(cell, part), "Output", snapshot))
    }

    /// The live screen of `run` (spec §3.5): the rows in use inside the document, or the whole
    /// screen when the program fills the pane. The box has the terminal's size: clipped in a
    /// narrower region, letterboxed in a wider one (spec §7.6).
    fn live(&mut self, run: RunId, live: &LiveScreen, full_screen: bool) -> AnyElement {
        let screen = &live.screen;
        let rows = if full_screen { screen.rows().len() } else { used_rows(screen) };
        let snapshot = self.snapshot(SnapshotKey::Screen(run, rows), live.revision, || {
            screen_snapshot(screen, rows, false, live.revision)
        });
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
        let caption = (!caption.is_empty()).then(|| {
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

    /// A snapshot from the cache, or built by `build` when `key` is not there at `revision`.
    fn snapshot(
        &mut self,
        key: SnapshotKey,
        revision: u64,
        build: impl FnOnce() -> GridSnapshot,
    ) -> Arc<GridSnapshot> {
        self.used_snapshots.insert(key);
        match self.snapshots.get(&key) {
            Some((cached, snapshot)) if *cached == revision => Arc::clone(snapshot),
            _ => {
                let snapshot = Arc::new(build());
                self.snapshots.insert(key, (revision, Arc::clone(&snapshot)));
                snapshot
            }
        }
    }

    /// A grid element with its own shaping cache, kept while the region is shown.
    fn grid(&mut self, id: String, label: &'static str, snapshot: Arc<GridSnapshot>) -> AnyElement {
        let id = SharedString::from(id);
        self.used_grids.insert(id.clone());
        let cache = self.grids.entry(id.clone()).or_default().clone();
        terminal_grid(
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
        )
        .into_any_element()
    }
}

/// The column one cell is drawn in; findable in headless tests by `console.cell.<id>`.
fn cell_column(cell: CellId) -> Div {
    div().debug_selector(move || format!("console.cell.{cell}")).w_full().flex().flex_col().gap_1()
}

/// The text shown instead of cells.
fn empty_text(text: &'static str) -> Stateful<Div> {
    identified(pane_id::EMPTY)
        .role(Role::Label)
        .aria_value(text)
        .text_color(rgb(color::MUTED))
        .child(text)
}
