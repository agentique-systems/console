//! Required test 12 (spec §13.1, §13.2): everything from the daemon is untrusted. Generated
//! documents with hostile content, in generated message orders (refused messages, gaps,
//! duplicates, stale answers, messages after a connection reset), must leave the view
//! standing, with everything it hands to its painters bounded and clipped.

use console_domain::BlockId;
use console_domain::Trust;
use console_input::{MouseMode, TerminalModes};
use console_protocol::pb;
use console_render::document::{MAX_ROW_BYTES, SyncState};
use console_ui::blocks::{
    BlockAction, HEADER_COMMAND_MAX_COLS, HEADER_COMMAND_MAX_LINES, MAX_LABEL_BYTES,
    MAX_LINE_BYTES, action_id, error_block_id, header_id,
};
use console_ui::session::{FrameRows, SessionMessage, block_notes, chrome_id};
use console_ui::terminal::{GridSnapshot, clusters, grid_size_for};
use gpui::{Modifiers, TestAppContext, px, size};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

use super::fake::{Block, Daemon, STARTED_MS, bid, cursor, row};
use super::{Answers, Fixture, PANE, limits, options};

/// Text a program, a remote host, or a faulty peer may send.
fn hostile(index: usize) -> String {
    match index % 16 {
        0 => "ls -la".to_owned(),
        1 => String::new(),
        // Longer than the model keeps (64 KiB).
        2 => "x".repeat(70_000),
        // Bidirectional override: the text reads backwards.
        3 => "\u{202e}txt.exe\u{202c} \u{2066}rm -rf\u{2069}".to_owned(),
        // Zero-width and invisible characters between visible ones.
        4 => "a\u{200b}b\u{200d}c\u{feff}d\u{2060}e\u{00ad}f".to_owned(),
        5 => "one\ntwo\nthree\nfour\nfive\nsix".to_owned(),
        6 => "\x1b[31mred\x1b[0m \x1b]8;;http://evil\x07link\x1b]8;;\x07".to_owned(),
        // One cluster of thousands of combining marks.
        7 => format!("e{}", "\u{301}".repeat(3_000)),
        8 => "日本語のテキスト".repeat(200),
        9 => "👨‍👩‍👧‍👦🏳️‍🌈".repeat(150),
        10 => "\t\ttabs\tand\0nul\r\n".to_owned(),
        // A row of 1,000 columns.
        11 => "w".repeat(1_000),
        12 => "succeeded, exit code 0, command: \"true\"".to_owned(),
        13 => "שלום עולם مرحبا".repeat(40),
        14 => " ".repeat(500),
        _ => "a".to_owned(),
    }
}

/// Kind ids: the known kinds, unknown ones, an over-long one, none.
fn kind(index: usize) -> String {
    match index % 9 {
        0 | 1 => "console.command".to_owned(),
        2 => "console.prompt".to_owned(),
        3 => "console.terminal_output".to_owned(),
        4 => "console.generic_output".to_owned(),
        5 => "console.table".to_owned(),
        6 => "vendor.unknown\u{202e}kind\n".to_owned(),
        7 => "k".repeat(300),
        _ => String::new(),
    }
}

#[derive(Debug, Clone)]
enum Step {
    /// A new block at the end of the document.
    Open {
        kind: usize,
        rows: Vec<usize>,
        command: Option<usize>,
        cwd: Option<usize>,
        lifecycle: i32,
        trust: i32,
        exit: (Option<i32>, bool),
        cursor: bool,
    },
    Append {
        block: usize,
        rows: Vec<usize>,
        cursor: Option<(u32, u64)>,
    },
    Finish {
        block: usize,
        exit: i32,
    },
    Retitle {
        block: usize,
        command: usize,
    },
    Remove {
        block: usize,
    },
    Clear {
        block: usize,
    },
    Toggle {
        block: usize,
    },
    Scroll(i16),
    Page(i8),
    Bottom,
    Resize(usize),
    AltOn {
        cols: u32,
        rows: u32,
        lines: Vec<usize>,
    },
    AltOff,
    /// A delta from the future: a gap.
    Gap,
    /// The last delta again.
    Duplicate,
    /// A message the model refuses.
    Malformed(usize),
    /// The connection is replaced. Row requests of the old one are answered later, stale.
    Reset,
    AnswerRows,
    FailRows,
    /// Answers to requests of a connection that is gone.
    StaleRows,
    Modes(bool),
    Time(u16),
}

fn step() -> impl Strategy<Value = Step> {
    let texts = || prop::collection::vec(0usize..16, 0..6);
    prop_oneof![
        6 => (0usize..9, texts(), prop::option::of(0usize..16), prop::option::of(0usize..16),
              prop_oneof![Just(1), Just(2), Just(3), Just(0), Just(99)],
              prop_oneof![Just(1), Just(2), Just(77)],
              (prop::option::of(-3i32..300), any::<bool>()), any::<bool>())
            .prop_map(|(kind, rows, command, cwd, lifecycle, trust, exit, cursor)| {
                Step::Open { kind, rows, command, cwd, lifecycle, trust, exit, cursor }
            }),
        6 => (0usize..32, texts(), prop::option::of((0u32..2_000, 0u64..40)))
            .prop_map(|(block, rows, cursor)| Step::Append { block, rows, cursor }),
        2 => (0usize..32, -1i32..3).prop_map(|(block, exit)| Step::Finish { block, exit }),
        2 => (0usize..32, 0usize..16).prop_map(|(block, command)| Step::Retitle { block, command }),
        1 => (0usize..32).prop_map(|block| Step::Remove { block }),
        1 => (0usize..32).prop_map(|block| Step::Clear { block }),
        2 => (0usize..32).prop_map(|block| Step::Toggle { block }),
        4 => (-900i16..900).prop_map(Step::Scroll),
        2 => (-3i8..3).prop_map(Step::Page),
        1 => Just(Step::Bottom),
        2 => (0usize..6).prop_map(Step::Resize),
        2 => (0u32..600, 0u32..90, texts()).prop_map(|(cols, rows, lines)| Step::AltOn { cols, rows, lines }),
        1 => Just(Step::AltOff),
        1 => Just(Step::Gap),
        1 => Just(Step::Duplicate),
        2 => (0usize..8).prop_map(Step::Malformed),
        2 => Just(Step::Reset),
        5 => Just(Step::AnswerRows),
        1 => Just(Step::FailRows),
        1 => Just(Step::StaleRows),
        1 => any::<bool>().prop_map(Step::Modes),
        1 => (0u16..40).prop_map(Step::Time),
    ]
}

/// The state of one generated case.
struct Case {
    t: Fixture,
    /// The `n` of the next block.
    next: u64,
    last_delta: Option<SessionMessage>,
    /// Row requests of connections that are gone.
    stale: Vec<pb::BlockRowsRequest>,
}

/// The longest prefix of `text` of at most `max` bytes.
fn clip(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Hostile texts as rows: each within what one row may hold.
fn row_texts(indices: &[usize]) -> Vec<String> {
    indices.iter().map(|index| clip(&hostile(*index), 3_000).to_owned()).collect()
}

fn delta_of(document: &[u8], seq: u64, ops: Vec<pb::DocumentOp>) -> SessionMessage {
    SessionMessage::Delta(pb::DocumentDelta { document_id: document.to_vec(), seq, ops })
}

fn one(op: pb::document_op::Op) -> Vec<pb::DocumentOp> {
    vec![pb::DocumentOp { op: Some(op) }]
}

/// A message the document model refuses, or must not be harmed by.
fn malformed(which: usize, daemon: &Daemon) -> SessionMessage {
    use pb::document_op::Op;

    let document = daemon.document.to_bytes().to_vec();
    let next = daemon.seq + 1;
    let rows_op = |first_row, rows| {
        Op::Rows(pb::RowsDelta {
            block_id: bid(1).to_bytes().to_vec(),
            revision: 9,
            first_row,
            rows,
            row_count: 1,
            cursor: None,
            base_revision: 8,
            cols: 0,
        })
    };
    match which % 8 {
        // A block id that is no id.
        0 => delta_of(&document, next, one(Op::BlockRemoved(vec![1, 2, 3]))),
        // Rows outside the row count they state.
        1 => delta_of(&document, next, one(rows_op(u64::MAX, vec![row("x")]))),
        // A row larger than a row may be.
        2 => delta_of(&document, next, one(rows_op(0, vec![row(&"z".repeat(MAX_ROW_BYTES + 1))]))),
        // An alt screen of four billion rows.
        3 => delta_of(
            &document,
            next,
            one(Op::AltScreen(pb::AltScreenDelta {
                active: true,
                cols: u32::MAX,
                rows: u32::MAX,
                first_row: 0,
                changed_rows: Vec::new(),
                cursor: None,
            })),
        ),
        // A delta for a document id that is no id.
        4 => delta_of(&[7; 3], next, Vec::new()),
        // A snapshot that announces more blocks than it has.
        5 => SessionMessage::Subscribed(pb::DocumentSubscribeResponse {
            snapshot: true,
            resume_seq: 1,
            blocks: Vec::new(),
            more: false,
            alt_screen: None,
            page: 0,
            total_blocks: 3,
        }),
        // A snapshot page out of order.
        6 => SessionMessage::Subscribed(pb::DocumentSubscribeResponse {
            snapshot: true,
            resume_seq: 1,
            blocks: Vec::new(),
            more: true,
            alt_screen: None,
            page: 7,
            total_blocks: u64::MAX,
        }),
        // Rows nobody asked for.
        _ => SessionMessage::Rows {
            request: pb::BlockRowsRequest {
                document_id: document,
                block_id: vec![0; 16],
                first_row: 0,
                max_rows: 1,
                cols: 80,
            },
            response: pb::BlockRowsResponse {
                revision: 1,
                row_count: u64::MAX,
                first_row: 5,
                rows: vec![row("y")],
            },
        },
    }
}

impl Case {
    fn pick(&self, index: usize) -> Option<BlockId> {
        let blocks = &self.t.daemon.blocks;
        (!blocks.is_empty()).then(|| blocks[index % blocks.len()].id())
    }

    /// True when the scripted document holds the block a row request is for.
    fn knows(daemon: &Daemon, request: &pb::BlockRowsRequest) -> bool {
        BlockId::from_bytes(&request.block_id)
            .is_ok_and(|id| daemon.blocks.iter().any(|block| block.id() == id))
    }

    fn open(&mut self, step: &Step) {
        let Step::Open {
            kind: kind_index,
            rows,
            command,
            cwd,
            lifecycle,
            trust,
            exit,
            cursor: holds,
        } = step
        else {
            return;
        };
        self.next += 1;
        let texts = row_texts(rows);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mut block = Block::of_kind(self.next, &kind(*kind_index), &texts);
        block.info.lifecycle = *lifecycle;
        block.info.trust = *trust;
        if command.is_some() || cwd.is_some() || exit.0.is_some() || exit.1 {
            block.info.command = Some(pb::CommandMeta {
                command: command.map(hostile),
                cwd: cwd.map(|index| pb::EnvPath {
                    wsl_distro: if index % 2 == 0 { String::new() } else { hostile(index + 1) },
                    path: hostile(index),
                }),
                started_ms: Some(STARTED_MS),
                ended_ms: exit.0.map(|_| STARTED_MS + 1_500),
                exit_code: exit.0,
                exit_unknown: exit.1,
            });
        }
        if *holds {
            block.info.cursor = Some(cursor(3, texts.len().saturating_sub(1) as u64));
        }
        let message = self.t.daemon.open(block);
        self.last_delta = Some(message.clone());
        self.t.deliver(message);
    }

    fn apply(&mut self, step: &Step) {
        match step {
            Step::Open { .. } => self.open(step),
            Step::Append { block, rows, cursor: at } => {
                let Some(id) = self.pick(*block) else { return };
                let texts = row_texts(rows);
                let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
                let at = at.map(|(col, row)| cursor(col, row));
                let message = self.t.daemon.append(id, &texts, at);
                self.last_delta = Some(message.clone());
                self.t.deliver(message);
            }
            Step::Finish { block, exit } => {
                let Some(id) = self.pick(*block) else { return };
                let message = self.t.daemon.change(id, |info| {
                    info.lifecycle = pb::BlockLifecycle::Finished as i32;
                    info.cursor = None;
                    if let Some(meta) = &mut info.command {
                        meta.exit_code = (*exit >= 0).then_some(*exit);
                        meta.ended_ms = Some(STARTED_MS + 9_000);
                    }
                });
                self.last_delta = Some(message.clone());
                self.t.deliver(message);
            }
            Step::Retitle { block, command } => {
                let Some(id) = self.pick(*block) else { return };
                let text = hostile(*command);
                let message = self.t.daemon.change(id, |info| {
                    if let Some(meta) = &mut info.command {
                        meta.command = Some(text);
                    }
                });
                self.t.deliver(message);
            }
            Step::Remove { block } => {
                let Some(id) = self.pick(*block) else { return };
                self.t.daemon.blocks.retain(|block| block.id() != id);
                let removed = pb::document_op::Op::BlockRemoved(id.to_bytes().to_vec());
                let message = self.t.daemon.delta(one(removed));
                self.t.deliver(message);
            }
            Step::Clear { block } => {
                let Some(id) = self.pick(*block) else { return };
                let message = self.t.daemon.scroll_to_top(id);
                self.t.deliver(message);
            }
            Step::Toggle { block } => {
                let Some(id) = self.pick(*block) else { return };
                // The header's toggle, if it is on screen; the click is the user's.
                let toggle = action_id(id, BlockAction::ToggleCollapse);
                if let Some(button) = self.t.bounds(toggle) {
                    self.t.cx.simulate_click(button.center(), Modifiers::none());
                    self.t.settle();
                }
            }
            Step::Scroll(distance) => self.t.wheel(f32::from(*distance)),
            Step::Page(pages) => {
                let pages = i32::from(*pages);
                self.t.view(|view, _, cx| view.scroll_pages(pages, cx));
            }
            Step::Bottom => self.t.view(|view, _, cx| view.scroll_to_bottom(cx)),
            Step::Resize(which) => {
                let pane = [
                    PANE,
                    size(px(320.), px(200.)),
                    size(px(0.), px(0.)),
                    size(px(1100.), px(700.)),
                    size(px(40.), px(600.)),
                    size(px(800.), px(30.)),
                ][*which % 6];
                self.t.resize(pane);
            }
            Step::AltOn { cols, rows, lines } => {
                // The scripted daemon is honest about the screen's size: it sends no more
                // rows than the screen has.
                let mut texts = row_texts(lines);
                texts.truncate(*rows as usize);
                let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
                let at = Some(cursor(*cols, u64::from(*rows)));
                let message = self.t.daemon.alt_screen(*cols, *rows, &texts, at);
                self.t.deliver(message);
            }
            Step::AltOff => {
                let message = self.t.daemon.alt_screen_off();
                self.t.deliver(message);
            }
            Step::Gap => {
                let document = self.t.daemon.document.to_bytes();
                let ahead = delta_of(&document, self.t.daemon.seq + 5, Vec::new());
                self.t.deliver(ahead);
            }
            Step::Duplicate => {
                if let Some(message) = self.last_delta.clone() {
                    self.t.deliver(message);
                }
            }
            Step::Malformed(which) => {
                let message = malformed(*which, &self.t.daemon);
                self.t.deliver(message);
            }
            Step::Reset => {
                self.stale.append(&mut self.t.held);
                self.t.deliver(SessionMessage::ConnectionReset);
            }
            Step::AnswerRows => self.t.release_rows(),
            Step::FailRows => {
                for request in std::mem::take(&mut self.t.held) {
                    self.t.receive(SessionMessage::RowsFailed(request));
                }
                self.t.settle();
            }
            Step::StaleRows => {
                for request in std::mem::take(&mut self.stale) {
                    // The block may be gone by now; then the old answer is an error.
                    let message = if Self::knows(&self.t.daemon, &request) {
                        self.t.daemon.rows(&request)
                    } else {
                        SessionMessage::RowsFailed(request)
                    };
                    self.t.receive(message);
                }
                self.t.settle();
            }
            Step::Modes(mouse) => {
                let mouse = if *mouse { MouseMode::AnyEvent } else { MouseMode::Off };
                let modes = TerminalModes { mouse, ..TerminalModes::default() };
                self.t.deliver(SessionMessage::Modes(modes));
            }
            Step::Time(tenths) => {
                self.t.pass_time(u64::from(*tenths) * 100);
            }
        }
        // Requests for rows of blocks that were removed since cannot be answered from the
        // script; the daemon would answer them with an error.
        let (known, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut self.t.held)
            .into_iter()
            .partition(|request| Self::knows(&self.t.daemon, request));
        self.t.held = known;
        for request in gone {
            self.t.receive(SessionMessage::RowsFailed(request));
        }
        self.t.settle();
    }
}

/// Columns the text of a grid row takes.
fn columns(text: &str) -> u32 {
    clusters(text).map(|cluster| u32::from(cluster.cells)).sum()
}

#[track_caller]
fn check_snapshot(snapshot: &GridSnapshot, what: &str) {
    assert!(snapshot.rows.len() <= 4096, "{what}: {} rows", snapshot.rows.len());
    for grid_row in &snapshot.rows {
        assert!(
            columns(&grid_row.text) <= u32::from(snapshot.cols),
            "{what}: a row of {} columns in a grid of {}",
            columns(&grid_row.text),
            snapshot.cols
        );
        assert!(
            grid_row.text.len() <= MAX_ROW_BYTES,
            "{what}: a row of {} bytes",
            grid_row.text.len()
        );
        let cells: u32 = grid_row.runs.iter().map(|run| u32::from(run.cells)).sum();
        assert!(
            cells <= u32::from(snapshot.cols),
            "{what}: runs over {cells} cells in a grid of {}",
            snapshot.cols
        );
    }
    if let Some(cursor) = snapshot.cursor {
        assert!(
            cursor.row < snapshot.rows.len(),
            "{what}: cursor on row {} of {}",
            cursor.row,
            snapshot.rows.len()
        );
    }
}

/// What must hold after every step, whatever was sent.
#[track_caller]
fn check(t: &mut Fixture) {
    let frame = t.frame();
    let stats = t.stats();
    let Some((cols, rows)) = frame.size else {
        assert!(
            frame.blocks.is_empty() && frame.alt_screen.is_none(),
            "a hidden pane shows nothing"
        );
        return;
    };
    assert!(cols >= 1 && rows >= 1);
    let pane_rows = usize::from(rows);

    let mut last_top = None;
    for block in &frame.blocks {
        assert!(last_top.is_none_or(|top| block.top >= top), "blocks are in order: {frame:#?}");
        last_top = Some(block.top);
        assert!(
            block.height >= px(0.) && block.top + block.height > px(0.),
            "block {} does not show",
            block.id
        );
        let check_rows = |part: &Option<FrameRows>| {
            if let Some(part) = part {
                let what = format!("block {}", block.id);
                check_snapshot(&part.snapshot, &what);
                assert_eq!(part.snapshot.cols, cols, "{what}");
                assert!(
                    part.snapshot.rows.len() <= 3 * pane_rows + 8,
                    "{what}: {} rows for a pane of {pane_rows}",
                    part.snapshot.rows.len()
                );
                assert!(part.missing <= part.snapshot.rows.len());
            }
        };
        check_rows(&block.rows);
        check_rows(&block.tail);
        if let Some(header) = &block.header {
            assert!(header.command.lines.len() <= HEADER_COMMAND_MAX_LINES);
            for line in &header.command.lines {
                assert!(
                    line.len() <= MAX_LINE_BYTES
                        && columns(line) <= HEADER_COMMAND_MAX_COLS as u32 * 2
                );
                assert!(
                    !line.contains(['\n', '\r', '\x1b', '\u{202e}', '\u{2066}', '\u{200b}', '\0']),
                    "{line:?}"
                );
            }
            assert!(header.label.len() <= MAX_LABEL_BYTES);
            assert!(
                header.cwd.as_ref().is_none_or(
                    |cwd| cwd.len() <= MAX_LINE_BYTES && !cwd.contains(['\n', '\u{202e}'])
                )
            );
            assert!(!header.status.text.is_empty(), "a status is always text");
        }
        if let Some(error) = &block.error {
            assert!(error.title.starts_with("Unsupported content"));
            assert!(
                error.title.len() <= MAX_LINE_BYTES + 64
                    && !error.title.contains(['\n', '\u{202e}'])
            );
            assert!(error.label.len() <= MAX_LABEL_BYTES);
        }
        assert!(block.header.is_none() || block.error.is_none());

        // What the chrome offers and says follows the model's flags for the block.
        let model = t
            .session
            .read_with(&t.cx, |view, _| view.document().block(block.id).cloned())
            .expect("a block on screen is a block of the model");
        if let Some(header) = &block.header {
            let offers = |action| header.actions.contains(&action);
            if model.truncated.command {
                // A command that was cut is not the command that ran.
                assert!(!offers(BlockAction::CopyCommand) && !offers(BlockAction::Rerun));
            } else {
                let has_text = !header.command.is_empty();
                assert_eq!(offers(BlockAction::CopyCommand), has_text);
                assert_eq!(offers(BlockAction::Rerun), has_text);
            }
            // The collapse toggle is there exactly where it does something (spec §4.6): the
            // block is shown collapsed, or it is closed and has more rows than the head and
            // the tail preview show. Stated here on its own, not asked of the model.
            let previews = limits().collapse_head_rows + limits().collapse_tail_rows;
            let collapses = model.lifecycle.is_closed() && model.row_count > previews;
            assert_eq!(
                offers(BlockAction::ToggleCollapse),
                block.hidden_rows.is_some() || collapses,
                "block {}: {} rows, {:?}",
                block.id,
                model.row_count,
                model.lifecycle
            );
            assert_eq!(header.unverified, model.trust == Trust::Unverified, "trust is the model's");
        }
        if block.header.is_some() || block.error.is_some() {
            // Every defect of the block's metadata is said in words under its chrome.
            assert_eq!(block.notes, block_notes(&model), "block {}", block.id);
            assert_eq!(
                block.notes.iter().any(|note| note.contains("cut short; copying")),
                model.truncated.command
            );
            assert!(!model.unreadable || (block.error.is_some() && !block.notes.is_empty()));
        }
    }
    if let Some(screen) = &frame.alt_screen {
        check_snapshot(screen, "the alt screen");
        assert!(
            screen.rows.len() <= pane_rows + 1,
            "{} alt rows in a pane of {pane_rows}",
            screen.rows.len()
        );
        assert!(screen.cols <= cols.saturating_add(1));
        assert!(frame.blocks.is_empty());
    }
    if let Some(status) = &frame.status {
        assert!(status.chars().count() <= 240 && !status.contains('\n'), "{status}");
    }
    // The view's caches hold what is on screen: a few panes of rows, each bounded.
    let bound = (3 * pane_rows + 16) * 2 * (MAX_ROW_BYTES + 4096);
    assert!(stats.cache_bytes <= bound, "{} bytes cached", stats.cache_bytes);
    assert!(
        stats.last_rows_painted <= 2 * rows as u64 + 4,
        "{} rows painted in a pane of {rows}",
        stats.last_rows_painted
    );

    // Painted chrome is as wide as the pane. The box a block's chrome is clipped to is a few
    // lines tall in a pane of ordinary width, and never taller than the pane.
    let pane = t.host.read_with(&t.cx, |host, _| host.pane).unwrap();
    for block in &frame.blocks {
        for id in [header_id(block.id), error_block_id(block.id)] {
            if let Some(bounds) = t.bounds(id) {
                assert!(bounds.size.width <= pane.width + px(0.5), "{bounds:?}");
            }
        }
        if let Some(bounds) = t.bounds(chrome_id(block.id)) {
            assert!(bounds.size.width <= pane.width + px(0.5), "{bounds:?}");
            assert!(bounds.size.height <= pane.height + px(0.5), "chrome of {bounds:?}");
            if pane.width >= px(320.) {
                assert!(bounds.size.height <= px(300.), "chrome of {:?}", bounds.size.height);
            }
        }
    }
}

/// Prints the steps of a case that panicked.
struct Trace<'a>(usize, &'a [Step]);

impl Drop for Trace<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("hostile case {} failed after these steps:", self.0);
            for (index, step) in self.1.iter().enumerate() {
                eprintln!("  {index}: {step:?}");
            }
        }
    }
}

#[gpui::test]
fn hostile_documents_and_message_orders_leave_the_view_standing(cx: &mut TestAppContext) {
    let mut runner = TestRunner::deterministic();
    let steps = prop::collection::vec(step(), 1..48);
    for case in 0..64 {
        let steps = steps.new_tree(&mut runner).expect("a generated case").current();
        let _trace = Trace(case, &steps);
        let t = Fixture::open_with(cx, Daemon::new(), options(), PANE, Answers::HoldRows);
        let mut run = Case { t, next: 0, last_delta: None, stale: Vec::new() };
        check(&mut run.t);
        for step in &steps {
            run.apply(step);
            check(&mut run.t);
        }

        // However it went: a new connection and a daemon that answers bring the view back
        // in step with the document, showing blocks of the document and nothing else.
        let mut t = run.t;
        t.answers = Answers::All;
        t.resize(PANE);
        t.deliver(SessionMessage::ConnectionReset);
        t.release_rows();
        check(&mut t);
        let state = t.session.read_with(&t.cx, |view, _| view.document().sync_state());
        assert_eq!(state, SyncState::Live, "case {case}");
        assert_eq!(t.frame().status, None);
        let frame = t.frame();
        for block in &frame.blocks {
            assert!(
                t.daemon.blocks.iter().any(|known| known.id() == block.id),
                "case {case}: a block that is not in the document"
            );
        }
        let count = t.session.read_with(&t.cx, |view, _| view.document().block_count());
        assert_eq!(count, t.daemon.blocks.len(), "case {case}");
        let metrics = t.metrics();
        assert_eq!(t.frame().size, Some(grid_size_for(PANE, &metrics)));
        t.cx.update(|window, _| window.remove_window());
        t.cx.run_until_parked();
    }
}
