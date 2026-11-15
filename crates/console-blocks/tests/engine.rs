//! The session engine with the real VT backend (spec §5.3, §5.5, §5.7, §6.4, §13.2;
//! Scenarios A, E, F, M). The numbered comments refer to the required tests of WP M1-13.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use console_blocks::engine::{
    CommandText, Desync, EngineConfig, EngineDiagnostic, EngineEvent, EventKind, FEED_SLICE,
    MarkerVerifier, SessionEngine, Verification, VerificationLoss, VerifiedEvent, VerifiedMarker,
};
use console_blocks::{
    AltScreen, BlockEntry, BlockHistory, CommandRecord, IgnoreReason, MarkerKind, MarkerTag,
    RowStore, SegAction, SegDiagnostic, SegInput, SegLimits, SegPhase, Segmenter, ShellMarker,
    SimpleRowStore,
};
use console_domain::{
    BlockId, BlockKind, BlockLifecycle, DocumentId, ExitInfo, ResourceId, Timestamp, Trust,
};
use console_terminal::{
    AlacrittyScreen, Attrs, Color, CursorState, MarkerSource, Modes, MouseEncoding, MouseTracking,
    Row, ScreenOptions, VtScreen,
};
use proptest::prelude::*;

type Engine = SessionEngine<AlacrittyScreen, SimpleRowStore>;

const T0: Timestamp = Timestamp(1_000);
const NONCE: &str = "5ec2e7";

/// The `n`-th block id of every test engine (1-based): ids are deterministic (ADR-021 §6).
fn id(n: u64) -> BlockId {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    bytes[9..].copy_from_slice(&n.to_be_bytes()[1..]);
    BlockId::from_bytes(&bytes).expect("a version-7 UUID")
}

fn sequential_ids() -> impl FnMut() -> BlockId + Send + 'static {
    let mut counter = 0;
    move || {
        counter += 1;
        id(counter)
    }
}

/// A scripted stand-in for the verifier of `console-shell`: `<nonce>[@aid];<verb>[;arg…]`
/// with plain-text arguments. The verb `!` stands for whatever makes the real verifier give
/// up on the session: an invalid hello without an aid, a conflicting one with the aid 1,
/// a revoked authenticator with any other aid.
fn fake_verifier(payload: &str) -> Verification {
    match parse_fake(payload) {
        Some(FakePayload::Poison(reason)) => Verification::Poisoned(reason),
        Some(FakePayload::Marker(marker)) => Verification::Verified(marker),
        None => Verification::Rejected,
    }
}

enum FakePayload {
    Marker(VerifiedMarker),
    Poison(VerificationLoss),
}

fn parse_fake(payload: &str) -> Option<FakePayload> {
    let mut fields = payload.split(';');
    let head = fields.next()?;
    let (nonce, aid) = match head.split_once('@') {
        Some((nonce, aid)) => (nonce, Some(aid.to_owned())),
        None => (head, None),
    };
    if nonce != NONCE {
        return None;
    }
    let verb = fields.next()?;
    let arg = fields.next();
    let event = match verb {
        "!" => {
            return Some(FakePayload::Poison(match aid.as_deref() {
                None => VerificationLoss::InvalidHello,
                Some("1") => VerificationLoss::ConflictingHello,
                Some(_) => VerificationLoss::Revoked,
            }));
        }
        "H" => VerifiedEvent::Hello { shell: arg?.to_owned(), version: fields.next()?.to_owned() },
        "P" => VerifiedEvent::PromptStart,
        "I" => VerifiedEvent::InputStart { prompt_level: false },
        "X" => VerifiedEvent::OutputStart {
            command: arg.map(|text| CommandText { text: text.to_owned(), truncated: false }),
        },
        "E" => VerifiedEvent::CommandEnd { exit: arg.and_then(|code| code.parse().ok()) },
        "W" => VerifiedEvent::Cwd(arg?.to_owned()),
        _ => VerifiedEvent::Other,
    };
    Some(FakePayload::Marker(VerifiedMarker { aid, event }))
}

/// A verified marker (OSC 7711 with the session nonce).
fn v(body: &str) -> String {
    format!("\x1b]7711;{NONCE};{body}\x1b\\")
}

/// An open-channel marker (OSC 133).
fn o(body: &str) -> String {
    format!("\x1b]133;{body}\x07")
}

fn config(cols: u16, rows: u16) -> EngineConfig {
    EngineConfig { cols, rows, ..EngineConfig::default() }
}

/// The coalesced change hints, whose number depends on how the stream is cut into calls.
fn is_hint(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::RowsChanged { .. }
            | EventKind::AltScreenRowsChanged { .. }
            | EventKind::ModesChanged
            | EventKind::Bell
    )
}

struct Rig {
    engine: Engine,
    events: Vec<EngineEvent>,
    replies: Vec<u8>,
    now: Timestamp,
    /// Largest and smallest number of bytes one `feed` call consumed.
    step_range: (usize, usize),
    /// Most work units one `feed` call used.
    most_work: usize,
}

impl Rig {
    fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(config(cols, rows))
    }

    fn with_config(config: EngineConfig) -> Self {
        Self::with_verifier(config, Box::new(fake_verifier))
    }

    fn with_verifier(config: EngineConfig, verifier: Box<dyn MarkerVerifier>) -> Self {
        let engine =
            Engine::new(ResourceId::new(), DocumentId::new(), config, verifier, sequential_ids())
                .expect("a screen");
        Self {
            engine,
            events: Vec::new(),
            replies: Vec::new(),
            now: T0,
            step_range: (0, usize::MAX),
            most_work: 0,
        }
    }

    /// Feeds everything, calling `feed` until it has consumed all bytes.
    fn feed(&mut self, bytes: impl AsRef<[u8]>) {
        let mut rest = bytes.as_ref();
        while !rest.is_empty() {
            let used = self.engine.feed(rest, self.now, &mut self.events, &mut self.replies);
            assert!(used > 0 && used <= rest.len(), "feed must make progress: {used}");
            self.step_range = (self.step_range.0.max(used), self.step_range.1.min(used));
            self.most_work = self.most_work.max(self.engine.last_feed_work());
            rest = &rest[used..];
        }
        self.engine.document().validate().expect("a valid document");
    }

    /// Feeds `bytes` cut at the given offsets.
    fn feed_cut(&mut self, bytes: &[u8], cuts: &[usize]) {
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (bytes.len() + 1)).collect();
        cuts.push(bytes.len());
        cuts.sort_unstable();
        let mut start = 0;
        for cut in cuts {
            self.feed(&bytes[start..cut]);
            start = cut;
        }
    }

    fn end(&mut self) {
        self.engine.session_ended(self.now, &mut self.events);
        self.engine.document().validate().expect("a valid document");
    }

    /// Takes the events so far, without revisions.
    fn take(&mut self) -> Vec<EventKind> {
        self.events.drain(..).map(|event| event.kind).collect()
    }

    /// Takes the events so far, without revisions and without change hints.
    fn take_structural(&mut self) -> Vec<EventKind> {
        self.take().into_iter().filter(|kind| !is_hint(kind)).collect()
    }

    fn entry(&self, block: BlockId) -> &BlockEntry {
        self.engine.document().get(block).expect("the block exists")
    }

    fn kinds(&self) -> Vec<BlockKind> {
        self.engine.document().blocks().map(|entry| entry.envelope.kind).collect()
    }

    fn all_rows(&mut self, block: BlockId) -> Vec<Row> {
        let cols = self.engine.size().0;
        let count = self.engine.row_count(block, cols).expect("the block exists");
        let rows = self.engine.rows(block, cols, 0, u32::MAX).expect("the block exists");
        assert_eq!(rows.len() as u64, count, "row_count and rows agree");
        rows
    }

    /// The text of every row of a block. The VT adapter trims trailing blank cells of a row
    /// that is not soft-wrapped (`console_terminal::Row::text`), so a prompt `"$ "` reads
    /// `"$"`; the cursor column shows that the blank was written.
    fn texts(&mut self, block: BlockId) -> Vec<String> {
        self.all_rows(block).into_iter().map(|row| row.text).collect()
    }

    /// Rows that reached the block's store.
    fn stored(&self, block: BlockId) -> Vec<String> {
        self.engine
            .store(block)
            .map(|store| store.as_slice().iter().map(|row| row.text.clone()).collect())
            .unwrap_or_default()
    }

    fn snapshot(&mut self) -> Snapshot {
        let ids: Vec<BlockId> =
            self.engine.document().blocks().map(|entry| entry.envelope.id).collect();
        let blocks = ids
            .into_iter()
            .map(|block| {
                let rows = self.all_rows(block);
                let entry = self.entry(block);
                BlockSnap {
                    id: block,
                    kind: entry.envelope.kind,
                    parent: entry.envelope.parent,
                    trust: entry.envelope.trust,
                    lifecycle: entry.envelope.lifecycle,
                    command: entry.command.clone(),
                    output_bytes: entry.output_bytes,
                    ends_without_newline: entry.ends_without_newline,
                    rows,
                }
            })
            .collect();
        Snapshot {
            blocks,
            events: self.events.iter().map(|e| e.kind.clone()).filter(|k| !is_hint(k)).collect(),
            alt_rows: self.engine.alt_screen_rows(),
            alt_bytes: self.engine.document().alt_screen_bytes(),
            modes: self.engine.modes(),
            title: self.engine.title().map(str::to_owned),
            cwd: self.engine.cwd().map(|cwd| (cwd.value.to_owned(), cwd.trust)),
            cursor: self.engine.cursor(),
            replies: self.replies.clone(),
        }
    }
}

/// Everything a client can observe that must not depend on how the stream was cut.
#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    blocks: Vec<BlockSnap>,
    events: Vec<EventKind>,
    alt_rows: Option<Vec<Row>>,
    alt_bytes: u64,
    modes: Modes,
    title: Option<String>,
    cwd: Option<(String, Trust)>,
    cursor: Option<(BlockId, u64, CursorState)>,
    replies: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
struct BlockSnap {
    id: BlockId,
    kind: BlockKind,
    parent: Option<BlockId>,
    trust: Trust,
    lifecycle: BlockLifecycle,
    command: Option<CommandRecord>,
    output_bytes: u64,
    ends_without_newline: bool,
    rows: Vec<Row>,
}

fn desyncs(events: &[EngineEvent]) -> Vec<Desync> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(EngineDiagnostic::Desync(what)) => Some(what),
            _ => None,
        })
        .collect()
}

fn opened(id: BlockId, kind: BlockKind, parent: Option<BlockId>, trust: Trust) -> EventKind {
    EventKind::BlockOpened { id, kind, parent, trust }
}

fn closed(id: BlockId) -> EventKind {
    EventKind::BlockClosed { id, lifecycle: BlockLifecycle::Finished }
}

fn rows_changed(block: BlockId, first_row: u64, row_count: u64) -> EventKind {
    EventKind::RowsChanged { block, first_row, row_count }
}

use BlockKind::{Command, GenericOutput, Prompt, TerminalOutput};

// ---- 1. a scripted integrated session ---------------------------------------------------

#[test]
fn a_scripted_session_gives_exact_blocks_rows_and_events_scenario_a() {
    let mut rig = Rig::new(80, 24);
    let stream = [
        v("H;bash;1"),
        v("W;/home/me"),
        v("P"),
        "$ ".to_owned(),
        v("I"),
        "echo hi\r\n".to_owned(),
        v("X;echo hi"),
        "hi\r\n".to_owned(),
        v("E;0"),
        v("P"),
        "$ ".to_owned(),
    ]
    .concat();
    rig.feed(&stream);

    let (p1, c1, o1, p2) = (id(1), id(2), id(3), id(4));
    let verified = Trust::Verified;
    let events = std::mem::take(&mut rig.events);
    let kinds: Vec<EventKind> = events.iter().map(|event| event.kind.clone()).collect();
    assert_eq!(
        kinds,
        [
            EventKind::ShellHello { shell: "bash".to_owned(), version: "1".to_owned() },
            EventKind::CwdChanged,
            opened(p1, Prompt, None, verified),
            rows_changed(p1, 0, 1),
            closed(p1),
            opened(c1, Command, None, verified),
            EventKind::BlockMetaChanged { id: c1 },
            EventKind::BlockMetaChanged { id: c1 },
            opened(o1, TerminalOutput, Some(c1), verified),
            rows_changed(o1, 0, 1),
            closed(o1),
            EventKind::BlockMetaChanged { id: c1 },
            closed(c1),
            opened(p2, Prompt, None, verified),
            rows_changed(p2, 0, 1),
        ]
    );
    // Every event produced its own revision, in order.
    let revisions: Vec<u64> = events.iter().map(|event| event.revision).collect();
    assert_eq!(revisions, (1..=events.len() as u64).collect::<Vec<_>>());
    assert_eq!(rig.engine.revision(), events.len() as u64);

    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);
    assert_eq!(rig.texts(p1), ["$ echo hi"]);
    assert_eq!(rig.texts(c1), [""; 0]);
    assert_eq!(rig.texts(o1), ["hi"]);
    assert_eq!(rig.texts(p2), ["$"]);

    let prompt = rig.entry(p1);
    assert_eq!(prompt.envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(prompt.envelope.trust, verified);
    assert_eq!(prompt.output_bytes, 11, "markers and the scanner's stand-in byte are not output");
    assert!(!prompt.ends_without_newline);

    let command = rig.entry(c1).command.clone().expect("command metadata");
    let text = command.command.expect("the command line");
    assert_eq!((text.value.as_str(), text.trust), ("echo hi", verified));
    let cwd = command.cwd.expect("the cwd");
    assert_eq!((cwd.value.as_str(), cwd.trust), ("/home/me", verified));
    let exit = command.exit.expect("the exit code");
    assert_eq!((exit.value, exit.trust), (ExitInfo::Code(0), verified));
    assert_eq!(rig.entry(c1).envelope.lifecycle, BlockLifecycle::Finished);

    let output = rig.entry(o1);
    assert_eq!(output.envelope.parent, Some(c1));
    assert_eq!(output.output_bytes, 4);
    assert_eq!(rig.entry(p2).envelope.lifecycle, BlockLifecycle::Active);

    // The cursor is in the open prompt, after its text; nothing was sent to the PTY.
    let (block, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row, cursor.row, cursor.col), (p2, 0, 0, 2));
    assert_eq!(rig.engine.cwd().map(|cwd| cwd.value), Some("/home/me"));
    assert_eq!(rig.engine.segmentation().phase, SegPhase::PromptStart);
    assert!(rig.replies.is_empty());
}

// ---- 2. a marker split across calls -----------------------------------------------------

/// A session with both channels, the alt screen, a clear, queries, and multi-byte text.
fn rich_stream() -> Vec<u8> {
    [
        "\x1b[?2004h".to_owned(),
        v("H;pwsh;1"),
        v("W;C:\\src"),
        v("P"),
        "\x1b]0;pwsh in src\x07\x1b[32mPS\x1b[m C:\\src> ".to_owned(),
        v("I"),
        "git log\r\n".to_owned(),
        v("X;git log"),
        "\x1b[?1049h\x1b[2J\x1b[H\x1b[7mcommit 1\x1b[m\r\n~\x1b[6n\x1b[?1049l".to_owned(),
        v("E;0"),
        v("P"),
        "PS C:\\src> ".to_owned(),
        v("I"),
        "printf h\u{e9}llo \u{4e2d}\r\n".to_owned(),
        v("X;printf"),
        "h\u{e9}llo \u{4e2d}".to_owned(),
        v("E;0"),
        v("P"),
        "PS> ".to_owned(),
        v("X;cls"),
        "\x1b[?25l\x1b[2J\x1b[3J\x1b[H\x1b[?25h".to_owned(),
        v("E;0"),
        v("P"),
        "PS> ".to_owned(),
        o("A;aid=9"),
        "$ ".to_owned(),
        o("C;aid=9"),
        "out\r\n\x1b[6n\x07".to_owned(),
        o("D;3;aid=9"),
        "\x1b]9;done\x07tail".to_owned(),
    ]
    .concat()
    .into_bytes()
}

#[test]
fn a_stream_cut_at_any_byte_gives_the_same_result_as_one_call() {
    let stream = rich_stream();
    let mut whole = Rig::new(40, 8);
    whole.feed(&stream);
    assert_eq!(desyncs(&whole.events), []);
    let expected = whole.snapshot();
    // The stream does what it is meant to: blocks on both channels, one alt-screen visit.
    assert_eq!(expected.blocks.iter().filter(|b| b.kind == Command).count(), 4);
    assert!(expected.events.contains(&EventKind::AltScreen { active: true }));
    assert!(expected.events.iter().any(|e| matches!(e, EventKind::ScrollBlockToTop { .. })));
    assert_eq!(expected.replies, b"\x1b[2;2R\x1b[2;1R");

    for cut in 0..=stream.len() {
        let mut rig = Rig::new(40, 8);
        rig.feed(&stream[..cut]);
        rig.feed(&stream[cut..]);
        assert_eq!(rig.snapshot(), expected, "cut at byte {cut}");
    }
    // And one byte at a time.
    let mut rig = Rig::new(40, 8);
    for byte in &stream {
        rig.feed([*byte]);
    }
    assert_eq!(rig.snapshot(), expected, "byte by byte");
}

// ---- 3. output without a trailing newline -----------------------------------------------

#[test]
fn output_without_newline_stays_in_its_block_and_the_prompt_is_a_new_one_scenario_f() {
    let mut rig = Rig::new(80, 24);
    rig.feed([v("P"), "$ ".into(), v("X;printf hello"), "hello".into(), v("E;0")].concat());
    let output = id(3);
    assert_eq!(rig.texts(output), ["hello"]);
    assert!(rig.entry(output).ends_without_newline, "the UI may show a no-newline marker");
    assert_eq!(rig.entry(output).envelope.lifecycle, BlockLifecycle::Finished);

    rig.feed([v("P"), "$ ".into()].concat());
    let prompt = id(4);
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);
    assert_eq!(rig.texts(prompt), ["$"], "the prompt starts on a fresh screen");
    assert_eq!(rig.texts(output), ["hello"], "and nothing was added to the output");
    let (block, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row, cursor.col), (prompt, 0, 2));
}

// ---- 4. a redraw with cursor movement ---------------------------------------------------

#[test]
fn a_progress_bar_redraws_inside_its_block_and_leaves_only_its_final_rows() {
    let mut rig = Rig::new(40, 10);
    rig.feed([v("P"), "$ fetch\r\n".into(), v("X;fetch")].concat());
    let (prompt, output) = (id(1), id(3));

    rig.feed("downloading\r\n[#   ]  25%\r");
    assert_eq!(rig.texts(output), ["downloading", "[#   ]  25%"]);
    rig.feed("[##  ]  50%\r");
    assert_eq!(rig.texts(output), ["downloading", "[##  ]  50%"]);
    // Cursor-up cannot leave the block's screen (spec §5.5 item 2): 99 rows up is row 0.
    rig.feed("[####] 100%\r\n\x1b[99A\x1b[1B\x1b[2Kdone\r\n");
    assert_eq!(rig.texts(output), ["downloading", "done", ""]);
    assert_eq!(rig.stored(output), [""; 0], "nothing is history while the block redraws");
    assert_eq!(rig.texts(prompt), ["$ fetch"], "the finished prompt block was not touched");

    rig.feed(v("E;0"));
    assert_eq!(rig.stored(output), ["downloading", "done"], "the final rows, once");
    assert_eq!(rig.texts(output), ["downloading", "done"]);
    assert_eq!(rig.texts(prompt), ["$ fetch"]);
}

// ---- 5. the alt screen -------------------------------------------------------------------

#[test]
fn a_full_screen_program_leaves_one_command_block_and_no_rows_scenario_e() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ nvim\r\n".into(), v("X;nvim")].concat());
    rig.take();

    rig.feed("\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[H~ file.txt\r\n~\x1b[6;1H-- INSERT --");
    assert_eq!(
        rig.take_structural(),
        [EventKind::AltScreen { active: true }],
        "entering the alt screen opens no block"
    );
    let alt = rig.engine.alt_screen_rows().expect("alt rows are readable while active");
    let texts: Vec<&str> = alt.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, ["~ file.txt", "~", "", "", "", "-- INSERT --"]);
    assert_eq!(rig.engine.alt_screen_cursor().map(|c| (c.row, c.col)), Some((5, 12)));
    assert_eq!(rig.engine.cursor(), None, "the cursor belongs to the alt screen");
    assert!(rig.engine.modes().alt_screen);
    assert_eq!(rig.engine.modes().mouse_tracking, MouseTracking::Click);
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);

    // Many frames later the program leaves.
    for frame in 0..50 {
        rig.feed(format!("\x1b[2J\x1b[Hframe {frame}\r\n"));
    }
    assert!(rig.take().contains(&EventKind::AltScreenRowsChanged { first_row: 0, count: 6 }));
    rig.feed("\x1b[?1006l\x1b[?1000l\x1b[?1049l");
    assert_eq!(rig.take_structural(), [EventKind::AltScreen { active: false }]);
    assert_eq!(rig.engine.alt_screen_rows(), None);
    assert!(!rig.engine.modes().alt_screen);

    rig.feed([v("E;0"), v("P"), "$ ".into()].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt], "exactly one command");
    let command = rig.entry(id(2)).command.clone().expect("command metadata");
    assert_eq!(command.command.map(|c| c.value), Some("nvim".to_owned()));
    assert_eq!(command.exit.map(|e| e.value), Some(ExitInfo::Code(0)));
    // No row of the program is in any block; its bytes were counted beside the blocks.
    let all: Vec<String> = (1..=4).flat_map(|n| rig.texts(id(n))).collect();
    assert_eq!(all, ["$ nvim", "$"]);
    assert_eq!(rig.entry(id(3)).output_bytes, 8, "the bytes of `CSI ? 1049 h`");
    assert!(rig.engine.document().alt_screen_bytes() > 900);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_block_can_be_read_and_can_close_while_the_alt_screen_is_shown() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;less log"), "loading\r\nmore".into()].concat());
    let output = id(3);
    rig.feed("\x1b[?47hpage one");
    assert_eq!(rig.texts(output), ["loading", "more"], "the primary screen is kept for it");

    // The program dies without leaving the alt screen; the shell reports the end.
    rig.feed(v("E;1"));
    assert_eq!(rig.texts(output), ["loading", "more"]);
    assert_eq!(rig.stored(output), ["loading", "more"]);
    assert!(rig.entry(output).ends_without_newline);
    // The prompt is drawn on the alt screen, which is still shown: no block for it.
    rig.feed([v("P"), "$ ".into()].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    assert!(rig.engine.alt_screen_rows().is_some());

    // Back on the primary screen, the next region starts clean.
    rig.feed(["\x1b[?47l".to_owned(), v("P"), "$ next".into()].concat());
    assert_eq!(rig.texts(id(4)), ["$ next"]);
    assert_eq!(rig.texts(output), ["loading", "more"]);
    assert_eq!(desyncs(&rig.events), []);
}

// ---- 6. `clear` typed as a command -------------------------------------------------------

#[test]
fn clear_typed_as_a_command_scrolls_the_next_prompt_to_the_top_scenario_m() {
    let mut rig = Rig::new(60, 10);
    // Two finished commands, as PowerShell under a pseudoconsole sends them.
    for (command, output) in [("dir", "a.txt\r\nb.txt\r\n"), ("echo x", "x\r\n")] {
        rig.feed(
            [
                v("P"),
                "\x1b[?25l\x1b[mPS C:\\src> \x1b[?25h".into(),
                v("I"),
                format!("\x1b[93m{command}\x1b[m\r\n"),
                v(&format!("X;{command}")),
                output.to_owned(),
                v("E;0"),
            ]
            .concat(),
        );
    }
    assert_eq!(rig.kinds().len(), 6);
    let before: Vec<BlockEntry> = rig.engine.document().blocks().cloned().collect();
    let rows_before: Vec<Vec<Row>> = (1..=6).map(|n| rig.all_rows(id(n))).collect();
    rig.take();

    // `cls`: the pseudoconsole hides the cursor, erases screen and scrollback, homes the
    // cursor, and shows it again. Nothing is drawn before the command ends.
    rig.feed(
        [
            v("P"),
            "PS C:\\src> ".into(),
            v("I"),
            "\x1b[93mcls\x1b[m\r\n".into(),
            v("X;cls"),
            "\x1b[?25l\x1b[2J\x1b[3J\x1b[m\x1b[H\x1b]0;Windows PowerShell\x07\x1b[?25h".into(),
            v("E;0"),
        ]
        .concat(),
    );
    assert_eq!(rig.texts(id(9)), [""; 0], "the cleared command shows nothing");
    assert!(
        !rig.take().iter().any(|kind| matches!(kind, EventKind::ScrollBlockToTop { .. })),
        "the scroll waits for the block it names"
    );

    rig.feed([v("P"), "\x1b[?25lPS C:\\src> \x1b[?25h".into()].concat());
    let prompt = id(10);
    assert_eq!(
        rig.take_structural(),
        [opened(prompt, Prompt, None, Trust::Verified), EventKind::ScrollBlockToTop { id: prompt }],
        "the new prompt is at the top of the pane"
    );
    assert_eq!(rig.texts(prompt), ["PS C:\\src>"]);

    // Earlier blocks remain, unchanged, reachable by scrolling up.
    let after: Vec<BlockEntry> = rig.engine.document().blocks().take(6).cloned().collect();
    assert_eq!(after, before);
    let rows_after: Vec<Vec<Row>> = (1..=6).map(|n| rig.all_rows(id(n))).collect();
    assert_eq!(rows_after, rows_before);
    assert_eq!(rig.texts(id(3)), ["a.txt", "b.txt"]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_clear_followed_by_output_does_not_scroll() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;watch")].concat());
    rig.feed("\x1b[H\x1b[2Jframe\r\n");
    rig.feed([v("E;0"), v("P"), "$ ".into()].concat());
    assert!(!rig.take().iter().any(|kind| matches!(kind, EventKind::ScrollBlockToTop { .. })));
    assert_eq!(rig.texts(id(3)), ["frame"]);

    // Blank output is not a draw: spaces after the clear still count as "nothing drawn".
    rig.feed(
        [v("X;clear"), "\x1b[H\x1b[2J   \r\n\x1b[H".into(), v("E;0"), v("P"), "$ ".into()].concat(),
    );
    assert!(rig.take().contains(&EventKind::ScrollBlockToTop { id: id(7) }));
}

#[test]
fn a_nested_shell_that_draws_after_a_clear_does_not_scroll() {
    // The open defect of ADR-021's amendment, at the engine: the outer command clears, then
    // a shell started inside it (another `aid`) draws its prompt.
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;ssh box"), "\x1b[H\x1b[2J".into()].concat());
    rig.feed([o("A;aid=77"), "box$ ".into(), o("C;aid=77"), "hi\r\n".into()].concat());
    rig.feed([v("E;0"), v("P"), "$ ".into()].concat());
    let scrolls: Vec<EventKind> = rig
        .take()
        .into_iter()
        .filter(|kind| matches!(kind, EventKind::ScrollBlockToTop { .. }))
        .collect();
    assert_eq!(scrolls, [], "something was drawn after the clear");
    // The nested shell's blocks sit under the outer command and are unverified.
    assert_eq!(
        rig.kinds(),
        [Prompt, Command, TerminalOutput, Prompt, Command, TerminalOutput, Prompt]
    );
    assert_eq!(rig.entry(id(4)).envelope.parent, Some(id(2)));
    assert_eq!(rig.entry(id(4)).envelope.trust, Trust::Unverified);
    assert_eq!(rig.texts(id(4)), ["box$"]);
    assert_eq!(rig.texts(id(6)), ["hi"]);
}

#[test]
fn segmentation_resets_a_clear_when_a_nested_shell_draws() {
    // The same defect at the state machine (the fix is in `segmenter.rs`).
    let run = |nested_draws: bool| {
        let mut segmenter = Segmenter::new(SegLimits::default(), sequential_ids());
        let mut actions = Vec::new();
        let marker = |kind, aid: &str| SegInput::Marker(ShellMarker::new(kind, true).with_aid(aid));
        for input in [
            marker(MarkerKind::PromptStart, "1"),
            marker(MarkerKind::OutputStart, "1"),
            SegInput::Clear { scrollback: false },
            marker(MarkerKind::PromptStart, "2"),
            SegInput::Output { len: 5, cursor_at_line_start: false, draws: nested_draws },
        ] {
            segmenter.handle(input, &mut actions);
        }
        actions.clear();
        segmenter.handle(marker(MarkerKind::CommandEnd { exit: Some(0) }, "1"), &mut actions);
        actions.contains(&SegAction::ScrollPromptToTop)
    };
    assert!(!run(true), "a nested shell drew after the clear: no scroll");
    assert!(run(false), "nothing was drawn after the clear: the next prompt goes to the top");
}

// ---- 7. clear during a command -----------------------------------------------------------

#[test]
fn a_clear_during_a_command_affects_only_that_block() {
    let mut rig = Rig::new(20, 6);
    rig.feed([v("P"), "$ run\r\n".into(), v("X;run")].concat());
    let (prompt, output) = (id(1), id(3));
    let lines: String = (0..10).map(|n| format!("line {n}\r\n")).collect();
    rig.feed(&lines);
    assert_eq!(rig.stored(output), ["line 0", "line 1", "line 2", "line 3", "line 4"]);
    rig.take();

    // ED 2 clears the block's screen only: its history stays, and the erased rows do not
    // become history (whatever the VT library does with them).
    rig.feed("\x1b[2J\x1b[H");
    assert_eq!(rig.stored(output), ["line 0", "line 1", "line 2", "line 3", "line 4"]);
    assert_eq!(rig.texts(output), ["line 0", "line 1", "line 2", "line 3", "line 4", ""]);
    assert_eq!(rig.take(), [rows_changed(output, 5, 1)]);
    rig.feed("after");
    assert_eq!(rig.texts(output)[5], "after");

    // ED 3 clears the block's history only: the screen keeps what it shows.
    rig.feed("\x1b[3J");
    assert_eq!(rig.stored(output), [""; 0]);
    assert_eq!(rig.texts(output), ["after"]);
    assert!(rig.take().contains(&rows_changed(output, 0, 1)));
    assert_eq!(rig.texts(prompt), ["$ run"], "no other block is affected");

    rig.feed([" all\r\n".to_owned(), v("E;0")].concat());
    assert_eq!(rig.texts(output), ["after all"]);
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_clear_at_the_prompt_scrolls_that_prompt_and_deletes_no_block() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;ls"), "a\r\n".into(), v("E;0")].concat());
    rig.feed([v("P"), "$ partial".into(), v("I")].concat());
    rig.take();
    // Ctrl-L: the shell clears and redraws its prompt.
    rig.feed("\x1b[H\x1b[2J$ partial");
    assert_eq!(rig.take_structural(), [EventKind::ScrollBlockToTop { id: id(4) }]);
    assert_eq!(rig.texts(id(4)), ["$ partial"], "the prompt was redrawn, not doubled");
    assert_eq!(rig.texts(id(3)), ["a"], "earlier blocks stay");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);
}

// ---- 8. scrolling ------------------------------------------------------------------------

#[test]
fn ten_thousand_lines_are_all_kept_in_order() {
    const LINES: usize = 10_000;
    let mut rig = Rig::new(80, 24);
    rig.feed([v("P"), "$ seq\r\n".into(), v("X;seq 10000")].concat());
    let output = id(3);
    let text: String = (0..LINES).map(|n| format!("line {n:05}\r\n")).collect();
    let bytes = text.as_bytes();

    // Fed in uneven pieces; half-way the ranges are consistent while the block is active.
    let half = bytes.len() / 2 + 7;
    for piece in bytes[..half].chunks(4093) {
        rig.feed(piece);
    }
    let cols = rig.engine.size().0;
    let so_far = std::str::from_utf8(&bytes[..half]).expect("ASCII");
    let expected: Vec<&str> = so_far.split("\r\n").collect();
    assert_eq!(expected.last(), Some(&"line 05"), "the stream is cut inside a line");
    let count = rig.engine.row_count(output, cols).expect("the block");
    assert_eq!(count, expected.len() as u64);
    let stored = rig.engine.store(output).expect("history").as_slice().len() as u64;
    assert_eq!(count - stored, 24, "history plus a full screen");
    // Ranges inside the history, across its end, inside the screen, and past the end.
    for (first, max) in [(0, 3), (17, 5), (stored - 3, 10), (count - 2, 9), (count, 4)] {
        let rows = rig.engine.rows(output, cols, first, max).expect("the block");
        let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        let end = (first + u64::from(max)).min(count) as usize;
        assert_eq!(texts, expected[first as usize..end], "range {first}+{max}");
    }
    let (block, row, _) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row), (output, count - 1));

    for piece in bytes[half..].chunks(777) {
        rig.feed(piece);
    }
    rig.feed(v("E;0"));
    let rows = rig.texts(output);
    assert_eq!(rows.len(), LINES, "none lost, none duplicated");
    for (n, row) in rows.iter().enumerate() {
        assert_eq!(*row, format!("line {n:05}"));
    }
    assert_eq!(rig.stored(output).len(), LINES);
    assert_eq!(rig.entry(output).output_bytes, bytes.len() as u64);
    assert_eq!(desyncs(&rig.events), []);
}

// ---- on any store ------------------------------------------------------------------------

fn engine_on<S: RowStore + Default>(cols: u16, rows: u16) -> SessionEngine<AlacrittyScreen, S> {
    SessionEngine::new(
        ResourceId::new(),
        DocumentId::new(),
        config(cols, rows),
        Box::new(fake_verifier),
        sequential_ids(),
    )
    .expect("a screen")
}

/// Feeds everything and returns the events.
fn drive<S: RowStore + Default>(
    engine: &mut SessionEngine<AlacrittyScreen, S>,
    bytes: impl AsRef<[u8]>,
) -> Vec<EngineEvent> {
    let (mut events, mut replies) = (Vec::new(), Vec::new());
    let mut rest = bytes.as_ref();
    while !rest.is_empty() {
        let used = engine.feed(rest, T0, &mut events, &mut replies);
        assert!(used > 0 && used <= rest.len());
        rest = &rest[used..];
    }
    events
}

/// Review finding 1 and its neighbours: rows that leave the hidden primary grid while the
/// alt screen is shown are kept, whatever happens before the alt screen ends.
fn resizes_during_the_alt_screen_lose_no_row<S: RowStore + Default>() {
    let lines: String = (0..6).map(|n| format!("l{n}\r\n")).collect();
    let command = [v("P"), "$ ".into(), v("X;cat"), lines].concat();
    let all = ["l0", "l1", "l2", "l3", "l4", "l5"];
    let output = id(3);
    let mut events = Vec::new();

    // Shrink, grow, and shrink again; then the program leaves the alt screen.
    let mut engine = engine_on::<S>(20, 6);
    drive(&mut engine, &command);
    drive(&mut engine, "\x1b[?1049hTUI");
    for (cols, rows) in [(20, 3), (20, 8), (20, 2)] {
        engine.resize(cols, rows, T0, &mut events);
        assert_eq!(logical_lines(&mut engine, output, 20)[..6], all, "while hidden");
    }
    drive(&mut engine, "\x1b[?1049l");
    assert_eq!(logical_lines(&mut engine, output, 20), [&all[..], &[""]].concat());
    drive(&mut engine, ["end\r\n".to_owned(), v("E;0")].concat());
    assert_eq!(logical_lines(&mut engine, output, 20), [&all[..], &["end"]].concat());

    // The block closes before the alt screen ends: its rows are complete at once, and the
    // rows the leaving sequence brings out later are not added a second time.
    let mut engine = engine_on::<S>(20, 6);
    drive(&mut engine, &command);
    drive(&mut engine, "\x1b[?1049hTUI");
    engine.resize(20, 3, T0, &mut events);
    drive(&mut engine, v("E;1"));
    assert_eq!(logical_lines(&mut engine, output, 20), all);
    drive(&mut engine, ["\x1b[?1049l".to_owned(), v("P"), "$ next".into()].concat());
    assert_eq!(logical_lines(&mut engine, output, 20), all);
    assert_eq!(logical_lines(&mut engine, id(4), 20), ["$ next"]);

    // The width changes too: the hidden grid is reflowed, and no character is lost.
    let long = "0123456789abcdefghij0123456789";
    let mut engine = engine_on::<S>(20, 6);
    drive(&mut engine, [v("P"), "$ ".into(), v("X;cat"), format!("{long}\r\nshort\r\n")].concat());
    drive(&mut engine, "\x1b[?1049hTUI");
    engine.resize(10, 4, T0, &mut events);
    engine.resize(40, 3, T0, &mut events);
    drive(&mut engine, "\x1b[?1049l");
    drive(&mut engine, ["end\r\n".to_owned(), v("E;0")].concat());
    assert_eq!(logical_lines(&mut engine, output, 40), [long, "short", "end"]);
    assert_eq!(desyncs(&events), []);
}

#[test]
fn resizes_during_the_alt_screen_lose_no_row_on_either_store() {
    resizes_during_the_alt_screen_lose_no_row::<SimpleRowStore>();
    resizes_during_the_alt_screen_lose_no_row::<BlockHistory>();
}

// ---- 1 and 8 again, with the reflowing history ------------------------------------------

/// The text of each logical line of a block laid out `cols` wide: rows joined by their
/// soft-wrap flags. Also checks that `row_count` and `rows` agree.
fn logical_lines<S: RowStore + Default>(
    engine: &mut SessionEngine<AlacrittyScreen, S>,
    block: BlockId,
    cols: u16,
) -> Vec<String> {
    let count = engine.row_count(block, cols).expect("the block exists");
    let rows = engine.rows(block, cols, 0, u32::MAX).expect("the block exists");
    assert_eq!(rows.len() as u64, count, "row_count and rows agree at {cols} columns");
    let mut lines: Vec<String> = Vec::new();
    let mut open = false;
    for row in rows {
        match lines.last_mut() {
            Some(line) if open => line.push_str(&row.text),
            _ => lines.push(row.text.clone()),
        }
        open = row.wrapped;
    }
    lines
}

/// Runs the scripted session of test 1 (with lines that wrap, styles, and wide characters)
/// and the 10,000 lines of test 8 on a store of type `S`, and reads every block back at the
/// PTY width and, for a store that reflows, at `narrow`. Returns the structural events.
fn session_on_store<S: RowStore + Default>(narrow: Option<u16>) -> Vec<EventKind> {
    const COLS: u16 = 80;
    let mut engine: SessionEngine<AlacrittyScreen, S> = SessionEngine::new(
        ResourceId::new(),
        DocumentId::new(),
        config(COLS, 24),
        Box::new(fake_verifier),
        sequential_ids(),
    )
    .expect("a screen");
    let mut events = Vec::new();
    let mut replies = Vec::new();
    let mut feed = |engine: &mut SessionEngine<AlacrittyScreen, S>, bytes: &[u8]| {
        let mut rest = bytes;
        while !rest.is_empty() {
            let used = engine.feed(rest, T0, &mut events, &mut replies);
            assert!(used > 0);
            rest = &rest[used..];
        }
    };
    let widths: Vec<u16> = std::iter::once(COLS).chain(narrow).collect();

    // The scripted session. 170 cells wrap into three rows at 80 columns.
    let long = "0123456789".repeat(17);
    let stream = [
        v("H;bash;1"),
        v("W;/home/me"),
        v("P"),
        "$ ".to_owned(),
        v("I"),
        "echo hi\r\n".to_owned(),
        v("X;echo hi"),
        format!("hi\r\n{long}\r\n\x1b[1;31mred\x1b[m and \u{4e2d}\u{6587}\r\n\r\nlast"),
        v("E;0"),
        v("P"),
        "$ ".to_owned(),
    ]
    .concat();
    feed(&mut engine, stream.as_bytes());
    let (prompt, command, output, next_prompt) = (id(1), id(2), id(3), id(4));
    let kinds: Vec<BlockKind> =
        engine.document().blocks().map(|entry| entry.envelope.kind).collect();
    assert_eq!(kinds, [Prompt, Command, TerminalOutput, Prompt]);
    let expected = ["hi", long.as_str(), "red and \u{4e2d}\u{6587}", "", "last"];
    for &cols in &widths {
        assert_eq!(logical_lines(&mut engine, prompt, cols), ["$ echo hi"], "{cols} columns");
        assert_eq!(logical_lines(&mut engine, command, cols), [""; 0]);
        assert_eq!(logical_lines(&mut engine, output, cols), expected, "{cols} columns");
        assert_eq!(logical_lines(&mut engine, next_prompt, cols), ["$"], "the live screen");
        // Styles survive the store, at any width.
        let rows = engine.rows(output, cols, 0, u32::MAX).expect("the block");
        let red = rows.iter().find(|row| row.text.starts_with("red")).expect("the red row");
        let (text, style) = red.styled().next().expect("a run");
        assert_eq!((text, style.fg), ("red", Color::Indexed(1)), "{cols} columns");
        assert!(style.attrs.contains(Attrs::BOLD));
    }
    assert_eq!(engine.row_count(output, COLS), Some(7), "1 + 3 + 1 + 1 + 1 rows as produced");
    if let Some(narrow) = narrow {
        let rows = |cells: u64| cells.div_ceil(u64::from(narrow)).max(1);
        // "red and " is 8 cells, the two wide characters are 4.
        let wanted = rows(2) + rows(170) + rows(12) + rows(0) + rows(4);
        assert_eq!(engine.row_count(output, narrow), Some(wanted), "{narrow} columns");
    }
    assert!(engine.document().get(output).expect("the block").ends_without_newline);

    // 10,000 lines through the same engine.
    const LINES: usize = 10_000;
    let text: String = (0..LINES).map(|n| format!("line {n:05}\r\n")).collect();
    let bytes = text.as_bytes();
    feed(&mut engine, [v("X;seq 10000")].concat().as_bytes());
    let scrolled = id(6);
    let half = bytes.len() / 2 + 7;
    for piece in bytes[..half].chunks(4093) {
        feed(&mut engine, piece);
    }
    // Half-way, while the block is active: history plus the live screen, in order.
    let so_far = std::str::from_utf8(&bytes[..half]).expect("ASCII");
    let lines_so_far: Vec<&str> = so_far.split("\r\n").collect();
    assert_eq!(logical_lines(&mut engine, scrolled, COLS), lines_so_far);
    let count = engine.row_count(scrolled, COLS).expect("the block");
    assert_eq!(count, lines_so_far.len() as u64);
    let (block, row, _) = engine.cursor().expect("a cursor");
    assert_eq!((block, row), (scrolled, count - 1));
    let around_the_join = engine.rows(scrolled, COLS, count - 26, 4).expect("the block");
    let texts: Vec<&str> = around_the_join.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, lines_so_far[lines_so_far.len() - 26..lines_so_far.len() - 22]);

    for piece in bytes[half..].chunks(777) {
        feed(&mut engine, piece);
    }
    feed(&mut engine, v("E;0").as_bytes());
    let all: Vec<String> = (0..LINES).map(|n| format!("line {n:05}")).collect();
    for &cols in &widths {
        assert_eq!(logical_lines(&mut engine, scrolled, cols), all, "{cols} columns");
    }
    assert_eq!(engine.row_count(scrolled, COLS), Some(LINES as u64));
    if let Some(narrow) = narrow {
        let per_line = 10u64.div_ceil(u64::from(narrow));
        assert_eq!(engine.row_count(scrolled, narrow), Some(LINES as u64 * per_line));
        let rows = engine.rows(scrolled, narrow, 2 * per_line, 2).expect("the block");
        let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(texts, ["line 00", "002"], "line 2, wrapped at {narrow} columns");
    }
    assert_eq!(desyncs(&events), []);
    events.into_iter().map(|event| event.kind).filter(|kind| !is_hint(kind)).collect()
}

#[test]
fn the_engine_and_the_reflowing_history_agree() {
    // Where WP M1-12 and M1-13 meet: the same session on both stores.
    let simple = session_on_store::<SimpleRowStore>(None);
    let history = session_on_store::<BlockHistory>(Some(7));
    assert_eq!(history, simple, "the store does not change what happens");
    assert!(simple.contains(&closed(id(6))));
}

// ---- 9. resize ---------------------------------------------------------------------------

#[test]
fn a_resize_touches_the_active_screen_and_no_closed_block() {
    let mut rig = Rig::new(20, 6);
    rig.feed(
        [v("P"), "$ one\r\n".into(), v("X;one"), "first output\r\n".into(), v("E;0")].concat(),
    );
    rig.feed([v("P"), "$ two\r\n".into(), v("X;two")].concat());
    let (closed_output, output) = (id(3), id(6));
    rig.feed("0123456789abcdefghij0123\r\nshort\r\n");
    assert_eq!(rig.texts(output), ["0123456789abcdefghij", "0123", "short", ""]);
    let closed_entries: Vec<BlockEntry> = rig.engine.document().blocks().take(4).cloned().collect();
    let closed_rows: Vec<Vec<Row>> = (1..=4).map(|n| rig.all_rows(id(n))).collect();
    rig.take();

    // Wider: the active screen reflows by the VT library's rules.
    rig.engine.resize(40, 6, rig.now, &mut rig.events);
    assert_eq!(rig.engine.size(), (40, 6));
    assert_eq!(rig.texts(output), ["0123456789abcdefghij0123", "short", ""]);
    assert_eq!(rig.take(), [rows_changed(output, 0, 3)]);

    // Shorter: rows pushed off the top become history of the same block, in order.
    rig.feed("x\r\ny\r\nz\r\n");
    rig.engine.resize(40, 3, rig.now, &mut rig.events);
    assert_eq!(rig.texts(output), ["0123456789abcdefghij0123", "short", "x", "y", "z", ""]);
    assert_eq!(rig.stored(output).len(), 3);
    assert_eq!(rig.engine.rows(output, 40, 4, 1).expect("the block")[0].text, "z");

    // The alt screen is resized too and is not reflowed; no block is touched.
    rig.feed("\x1b[?1049h\x1b[Hfull screen program");
    rig.engine.resize(12, 4, rig.now, &mut rig.events);
    let alt = rig.engine.alt_screen_rows().expect("alt rows");
    assert_eq!(alt.len(), 4);
    assert_eq!(alt[0].text, "full screen", "cut off, not wrapped");
    assert!(rig.take().contains(&EventKind::AltScreenRowsChanged { first_row: 0, count: 4 }));
    rig.feed("\x1b[?1049l");
    rig.engine.resize(40, 6, rig.now, &mut rig.events);
    rig.feed(["end\r\n".to_owned(), v("E;0")].concat());
    let text: String = rig.texts(output).concat();
    assert_eq!(text, "0123456789abcdefghij0123shortxyzend", "no row lost or doubled");

    let entries: Vec<BlockEntry> = rig.engine.document().blocks().take(4).cloned().collect();
    assert_eq!(entries, closed_entries, "closed blocks are untouched");
    let rows: Vec<Vec<Row>> = (1..=4).map(|n| rig.all_rows(id(n))).collect();
    assert_eq!(rows, closed_rows);
    assert_eq!(rig.texts(closed_output), ["first output"]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn rows_pushed_off_the_hidden_primary_grid_are_kept_when_the_alt_screen_ends() {
    // Review finding 1: a shrinking resize while the alt screen is shown scrolls rows of the
    // primary grid into the VT library's history; they come out with the leaving sequence.
    let mut rig = Rig::new(20, 6);
    rig.feed("l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5");
    rig.feed("\x1b[?1049h");
    rig.engine.resize(20, 3, rig.now, &mut rig.events);
    rig.feed("\x1b[?1049l");
    assert_eq!(rig.texts(id(1)), ["l0", "l1", "l2", "l3", "l4", "l5"]);
}

#[test]
fn a_row_hint_covers_the_open_line_of_the_history() {
    // Review finding 2: the last history row of an open logical line can still change.
    let mut engine: SessionEngine<AlacrittyScreen, BlockHistory> = SessionEngine::new(
        ResourceId::new(),
        DocumentId::new(),
        config(10, 3),
        Box::new(fake_verifier),
        sequential_ids(),
    )
    .expect("a screen");
    let (mut events, mut replies) = (Vec::new(), Vec::new());
    let stream = [v("P"), "$ ".into(), v("X;cat"), "abcdefghijklmnopqrstuvwxy\r\n".into()].concat();
    assert_eq!(engine.feed(stream.as_bytes(), T0, &mut events, &mut replies), stream.len());
    let output = id(3);
    engine.resize(20, 3, T0, &mut events);
    events.clear();
    assert_eq!(engine.rows(output, 20, 0, 1).expect("the block")[0].text, "abcdefghij");

    assert_eq!(engine.feed(b"x\r\ny\r\nz\r\n", T0, &mut events, &mut replies), 9);
    assert_eq!(engine.rows(output, 20, 0, 1).expect("the block")[0].text, "abcdefghijklmnopqrst");
    let hinted_from: Vec<u64> = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::RowsChanged { block, first_row, .. } if block == output => Some(first_row),
            _ => None,
        })
        .collect();
    assert_eq!(hinted_from, [0], "row 0 changed, so the hint starts there");
}

// ---- 10. synchronized update -------------------------------------------------------------

#[test]
fn a_synchronized_update_holds_row_events_until_it_ends_or_times_out() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;draw")].concat());
    let output = id(3);
    rig.take();
    assert_eq!(rig.engine.next_deadline(), None, "nothing to wait for");

    rig.feed("\x1b[?2026hframe one\r\n");
    assert_eq!(rig.take(), [EventKind::ModesChanged], "no row event during the update");
    assert_eq!(rig.engine.next_deadline(), Some(Timestamp(T0.0 + 150)));
    rig.now = Timestamp(T0.0 + 50);
    rig.feed("frame two\r\n");
    assert_eq!(rig.take(), []);
    // The state itself is current: only the event is held.
    assert_eq!(rig.texts(output), ["frame one", "frame two", ""]);
    rig.engine.tick(Timestamp(T0.0 + 100), &mut rig.events);
    assert_eq!(rig.take(), [], "the timeout has not passed");

    rig.feed("\x1b[?2026l");
    assert_eq!(rig.take(), [EventKind::ModesChanged, rows_changed(output, 0, 3)]);
    assert_eq!(rig.engine.next_deadline(), None);

    // A program that never ends its update is cut off after the timeout.
    rig.now = Timestamp(T0.0 + 1_000);
    rig.feed("\x1b[?2026hstuck");
    assert_eq!(rig.take(), [EventKind::ModesChanged]);
    let deadline = rig.engine.next_deadline().expect("a deadline");
    assert_eq!(deadline, Timestamp(T0.0 + 1_150));
    rig.engine.tick(Timestamp(deadline.0 - 1), &mut rig.events);
    assert_eq!(rig.take(), []);
    rig.engine.tick(deadline, &mut rig.events);
    assert_eq!(rig.take(), [EventKind::ModesChanged, rows_changed(output, 0, 3)]);
    assert!(!rig.engine.modes().synchronized_update);
    assert_eq!(rig.engine.next_deadline(), None);

    // A block that closes during an update reports its rows before it closes.
    rig.feed(["\x1b[?2026h!".to_owned(), v("E;0")].concat());
    let events = rig.take();
    assert_eq!(
        events,
        [
            rows_changed(output, 0, 3),
            closed(output),
            EventKind::BlockMetaChanged { id: id(2) },
            closed(id(2)),
            EventKind::ModesChanged
        ]
    );
}

#[test]
fn an_overdue_synchronized_update_ends_at_the_next_feed_without_a_tick() {
    // A busy worker that only feeds must not hold rows back beyond the timeout plus one call.
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;draw"), "\x1b[?2026hone\r\n".into()].concat());
    let output = id(3);
    rig.take();
    rig.now = Timestamp(T0.0 + 149);
    rig.feed("two\r\n");
    assert_eq!(rig.take(), [], "within the timeout");
    rig.now = Timestamp(T0.0 + 150);
    rig.feed("three\r\n");
    assert_eq!(
        rig.take(),
        [rows_changed(output, 0, 3), EventKind::ModesChanged, rows_changed(output, 0, 4)],
        "what was held is reported first, then this call's rows"
    );
    assert!(!rig.engine.modes().synchronized_update);
    // The program is still inside its update and says so again: a new hold begins.
    rig.feed("\x1b[?2026hfour");
    assert_eq!(rig.take(), [EventKind::ModesChanged]);
    assert_eq!(rig.engine.next_deadline(), Some(Timestamp(T0.0 + 300)));
}

// ---- 11. carry-over ----------------------------------------------------------------------

#[test]
fn terminal_modes_and_the_pen_outlive_their_block() {
    let mut rig = Rig::new(30, 6);
    // Set at the prompt: bracketed paste, mouse reporting with SGR encoding, focus events,
    // kitty keyboard flags (pushed), application cursor keys and keypad, a red background.
    rig.feed(
        [
            v("P"),
            "\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[>5u\x1b[?1h\x1b=".into(),
            "\x1b[1;41m$ ".into(),
        ]
        .concat(),
    );
    let at_prompt = rig.engine.modes();
    assert_eq!(
        at_prompt,
        Modes {
            alt_screen: false,
            bracketed_paste: true,
            mouse_tracking: MouseTracking::Drag,
            mouse_encoding: MouseEncoding::Sgr,
            focus_events: true,
            app_cursor: true,
            app_keypad: true,
            kitty_keyboard: 5,
            synchronized_update: false,
        }
    );

    // During the next command, on its fresh screen.
    rig.feed([v("X;cmd"), "out".into()].concat());
    let output = id(3);
    assert_eq!(rig.engine.modes(), at_prompt);
    let (block, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row, cursor.row, cursor.col), (output, 0, 0, 3), "a fresh screen");
    let rows = rig.all_rows(output);
    assert_eq!(rows.len(), 1, "the pen's background did not paint the new screen");
    let (text, style) = rows[0].styled().next().expect("a run");
    assert_eq!(text, "out");
    assert_eq!(style.bg, Color::Indexed(1), "the pen the shell set is still in force");
    assert!(style.attrs.contains(Attrs::BOLD));

    // The kitty flags are a stack: a program's push and pop leave the shell's flags.
    rig.feed("\x1b[>1u");
    assert_eq!(rig.engine.modes().kitty_keyboard, 1);
    rig.feed(["\x1b[<u\r\n".to_owned(), v("E;0"), v("P"), "$ ".into()].concat());
    assert_eq!(rig.engine.modes(), at_prompt, "and at the next prompt");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);

    // What the shell switches off stays off in later blocks too.
    rig.feed(["\x1b[?2004l\x1b[<u\x1b[m".to_owned(), v("X;next"), "plain".into()].concat());
    let modes = rig.engine.modes();
    assert!(!modes.bracketed_paste);
    assert_eq!(modes.kitty_keyboard, 0);
    assert_eq!(modes.mouse_tracking, MouseTracking::Drag);
    let rows = rig.all_rows(id(6));
    assert_eq!(rows[0].styled().next().expect("a run").1.bg, Color::Default);
}

#[test]
fn a_scroll_region_and_origin_mode_do_not_outlive_their_block() {
    let mut rig = Rig::new(20, 6);
    // The first command leaves a scroll region and origin mode behind, cursor far down.
    rig.feed(
        [v("P"), "$ ".into(), v("X;odd"), "\x1b[2;3r\x1b[?6h\x1b[2;5Hleft".into(), v("E;0")]
            .concat(),
    );
    assert_eq!(rig.texts(id(3)), ["", "", "    left"]);
    rig.feed([v("P"), "$ ".into(), v("X;seq")].concat());
    let output = id(6);
    let (_, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((row, cursor.row, cursor.col), (0, 0, 0), "the cursor starts at the top left");
    // Ten lines scroll through the whole screen, not through a two-row region.
    let lines: String = (0..10).map(|n| format!("n{n}\r\n")).collect();
    rig.feed([lines, v("E;0")].concat());
    let expected: Vec<String> = (0..10).map(|n| format!("n{n}")).collect();
    assert_eq!(rig.texts(output), expected);
}

// ---- 12. no integration ------------------------------------------------------------------

#[test]
fn without_integration_output_goes_to_generic_blocks_split_on_clear_and_idle() {
    let mut rig = Rig::new(40, 6);
    // A pseudoconsole's start-up noise opens nothing (spec §5.3).
    rig.feed("\x1b[?9001h\x1b[?1004h\x1b[?25l\x1b[m\x1b]0;cmd.exe\x07\x1b[?25h");
    assert_eq!(rig.kinds(), [BlockKind::Prompt; 0]);
    assert_eq!(rig.engine.title(), Some("cmd.exe"));
    assert_eq!(rig.engine.next_deadline(), None, "no block is open, so no idle split is due");

    rig.feed("C:\\> dir\r\na.txt\r\n");
    let first = id(1);
    assert_eq!(rig.kinds(), [GenericOutput]);
    assert_eq!(rig.entry(first).envelope.trust, Trust::Unverified);
    assert_eq!(rig.texts(first), ["C:\\> dir", "a.txt", ""]);
    rig.take();

    // A full clear starts a new block; the old one keeps what it showed.
    rig.feed("\x1b[H\x1b[2J");
    assert_eq!(rig.take_structural(), [closed(first)]);
    assert_eq!(rig.texts(first), ["C:\\> dir", "a.txt"]);
    assert_eq!(rig.kinds(), [GenericOutput], "the new block opens with its first visible byte");
    rig.feed("C:\\> ");
    let second = id(2);
    assert_eq!(
        rig.take_structural(),
        [
            opened(second, GenericOutput, None, Trust::Unverified),
            EventKind::ScrollBlockToTop { id: second }
        ]
    );
    assert_eq!(rig.texts(second), ["C:\\>"]);

    // 30 minutes without output split the block; the caller sleeps until then.
    let idle = 30 * 60 * 1_000;
    assert_eq!(rig.engine.next_deadline(), Some(Timestamp(T0.0 + idle)));
    rig.engine.tick(Timestamp(T0.0 + idle - 1), &mut rig.events);
    assert_eq!(rig.take(), []);
    rig.now = Timestamp(T0.0 + 5_000);
    rig.feed("x");
    assert_eq!(
        rig.engine.next_deadline(),
        Some(Timestamp(T0.0 + 5_000 + idle)),
        "output restarts it"
    );
    rig.take();
    rig.engine.tick(Timestamp(T0.0 + 5_000 + idle), &mut rig.events);
    assert_eq!(rig.take(), [rows_changed(second, 0, 1), closed(second)]);
    assert_eq!(rig.engine.next_deadline(), None);
    rig.now = Timestamp(T0.0 + 3 * idle);
    rig.feed("later\r\n");
    assert_eq!(rig.kinds(), [GenericOutput, GenericOutput, GenericOutput]);
    assert_eq!(rig.texts(second), ["C:\\> x"]);
    assert_eq!(rig.texts(id(3)), ["later", ""]);
    assert_eq!(rig.engine.segmentation().phase, SegPhase::NotIntegrated);
}

#[test]
fn an_idle_split_waits_for_the_end_of_a_character_or_sequence() {
    let idle = 30 * 60 * 1_000;
    // The stream stops inside a three-byte character.
    let mut rig = Rig::new(40, 6);
    rig.feed(b"ab\xe4\xb8");
    rig.take();
    rig.engine.tick(Timestamp(T0.0 + idle), &mut rig.events);
    assert_eq!(rig.take(), [], "the block cannot be split inside a character");
    assert_eq!(rig.engine.next_deadline(), None, "and there is nothing to wait for");
    rig.now = Timestamp(T0.0 + 2 * idle);
    rig.feed(b"\xadcd");
    assert_eq!(rig.kinds(), [GenericOutput, GenericOutput]);
    assert_eq!(rig.texts(id(1)), ["ab\u{4e2d}"], "the character is whole, in the old block");
    assert_eq!(rig.entry(id(1)).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.texts(id(2)), ["cd"]);

    // The stream stops inside a control sequence: it still takes effect, for the session.
    let mut rig = Rig::new(40, 6);
    rig.feed("x\x1b[3");
    rig.engine.tick(Timestamp(T0.0 + idle), &mut rig.events);
    rig.feed("1mred");
    assert_eq!(rig.texts(id(1)), ["x"]);
    let rows = rig.all_rows(id(2));
    let (text, style) = rows[0].styled().next().expect("a run");
    assert_eq!((text, style.fg), ("red", Color::Indexed(1)));
    assert_eq!(desyncs(&rig.events), []);
}

// ---- 13. verified and unverified ---------------------------------------------------------

#[test]
fn only_the_nonce_channel_yields_verified_blocks() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;ls"), "a\r\n".into(), v("E;0")].concat());
    for n in 1..=3 {
        assert_eq!(rig.entry(id(n)).envelope.trust, Trust::Verified, "block {n}");
    }
    let exit = rig.entry(id(2)).command.clone().and_then(|c| c.exit).expect("an exit");
    assert_eq!(exit.trust, Trust::Verified);
    rig.take();

    // A wrong nonce: ignored with a diagnostic, nothing is created, nothing is downgraded.
    rig.feed("\x1b]7711;000000;P\x07evil$ \x1b]7711;000000;X;rm -rf\x07\x1b]7711;;E;0\x07");
    let events = rig.take_structural();
    let rejected = EventKind::Diagnostic(EngineDiagnostic::PrivateMarkerRejected);
    assert_eq!(events.iter().filter(|kind| **kind == rejected).count(), 3);
    assert_eq!(
        rig.kinds(),
        [Prompt, Command, TerminalOutput, GenericOutput],
        "the text between them is plain output after the command"
    );
    assert_eq!(rig.texts(id(4)), ["evil$"]);
    assert_eq!(
        rig.entry(id(4)).envelope.trust,
        Trust::Verified,
        "labelled by the last verified boundary"
    );

    // OSC 133 from anywhere: blocks, but unverified ones.
    rig.feed(
        [o("A"), "% ".into(), o("B"), "id\r\n".into(), o("C"), "uid=0\r\n".into(), o("D;7")]
            .concat(),
    );
    assert_eq!(
        rig.kinds(),
        [Prompt, Command, TerminalOutput, GenericOutput, Prompt, Command, TerminalOutput]
    );
    for n in 5..=7 {
        assert_eq!(rig.entry(id(n)).envelope.trust, Trust::Unverified, "block {n}");
    }
    let exit = rig.entry(id(6)).command.clone().and_then(|c| c.exit).expect("an exit");
    assert_eq!((exit.value, exit.trust), (ExitInfo::Code(7), Trust::Unverified));
    assert_eq!(rig.texts(id(7)), ["uid=0"]);

    // An unverified marker cannot end what the verified shell started (ADR-021 §1).
    rig.feed([v("P"), "$ ".into(), v("X;sleep"), o("D;0"), o("A")].concat());
    let command = id(9);
    assert_eq!(rig.entry(command).envelope.lifecycle, BlockLifecycle::Active);
    rig.feed(v("E;5"));
    let exit = rig.entry(command).command.clone().and_then(|c| c.exit).expect("an exit");
    assert_eq!((exit.value, exit.trust), (ExitInfo::Code(5), Trust::Verified));
}

/// `entry` with every trust label withdrawn, and nothing else changed.
fn unverified(entry: &BlockEntry) -> BlockEntry {
    let mut entry = entry.clone();
    entry.envelope.trust = Trust::Unverified;
    if let Some(command) = &mut entry.command {
        if let Some(text) = &mut command.command {
            text.trust = Trust::Unverified;
        }
        if let Some(cwd) = &mut command.cwd {
            cwd.trust = Trust::Unverified;
        }
        if let Some(exit) = &mut command.exit {
            exit.trust = Trust::Unverified;
        }
    }
    entry
}

/// Whether any label of `entry` says `Verified`.
fn any_verified(entry: &BlockEntry) -> bool {
    unverified(entry) != *entry
}

fn opened_verified(events: &[EngineEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event.kind, EventKind::BlockOpened { trust: Trust::Verified, .. }))
}

#[test]
fn a_poisoned_verifier_withdraws_verification_from_the_whole_session() {
    // ADR-008 Amendment B and the ADR-021 amendment: the verifier gives up on its tenth
    // payload (a second hello), with two closed verified commands and one running.
    let mut calls = 0;
    let verifier = move |payload: &str| {
        calls += 1;
        if calls == 10 {
            Verification::Poisoned(VerificationLoss::ConflictingHello)
        } else {
            fake_verifier(payload)
        }
    };
    let mut rig = Rig::with_verifier(config(40, 6), Box::new(verifier));
    rig.feed(v("W;/home/me"));
    rig.feed([v("P"), "$ ".into(), v("X;ls"), "a\r\n".into(), v("E;0")].concat());
    rig.feed(
        [
            v("P"),
            "$ ".into(),
            v("X;false"),
            "b
"
            .into(),
            v("E;1"),
        ]
        .concat(),
    );
    rig.feed([v("P"), "$ ".into(), v("X;sleep 9"), "partial".into()].concat());
    let command = [Prompt, Command, TerminalOutput];
    assert_eq!(rig.kinds(), [command, command, command].concat());
    let before: Vec<BlockEntry> = rig.engine.document().blocks().cloned().collect();
    assert!(before.iter().all(|entry| entry.envelope.trust == Trust::Verified));
    let ids: Vec<BlockId> = before.iter().map(|entry| entry.envelope.id).collect();
    let rows_before: Vec<Vec<Row>> = ids.iter().map(|block| rig.all_rows(*block)).collect();
    let first = before[1].command.clone().expect("command metadata");
    assert_eq!(
        first.command.map(|text| (text.value, text.trust)),
        Some(("ls".into(), Trust::Verified))
    );
    assert_eq!(
        first.cwd.map(|cwd| (cwd.value, cwd.trust)),
        Some(("/home/me".into(), Trust::Verified))
    );
    assert_eq!(
        first.exit.map(|exit| (exit.value, exit.trust)),
        Some((ExitInfo::Code(0), Trust::Verified))
    );
    assert_eq!(rig.engine.cwd().map(|cwd| cwd.trust), Some(Trust::Verified));
    let revision = rig.engine.revision();
    rig.take();

    rig.feed(v("H;sh;1"));
    assert_eq!(
        rig.take_structural(),
        [
            EventKind::VerificationLost { reason: VerificationLoss::ConflictingHello },
            EventKind::BlockClosed { id: id(9), lifecycle: BlockLifecycle::Interrupted },
            EventKind::BlockMetaChanged { id: id(8) },
            EventKind::BlockClosed { id: id(8), lifecycle: BlockLifecycle::Interrupted },
            EventKind::CwdChanged,
        ],
        "one event with the reason; the running command ends as when its shell is gone"
    );
    assert!(rig.engine.revision() > revision);
    assert_eq!(rig.engine.cwd(), None, "the shell that reported it is no longer followed");
    assert_eq!(rig.engine.segmentation().phase, SegPhase::NotIntegrated);

    // Every label is gone: on blocks closed long ago, on the ones that were open, on every
    // field. Nothing else changed in what was closed: content, command text, exit codes.
    let after: Vec<BlockEntry> = rig.engine.document().blocks().cloned().collect();
    assert!(!after.iter().any(any_verified));
    let closed_before: Vec<BlockEntry> = before[..7].iter().map(unverified).collect();
    assert_eq!(after[..7], closed_before);
    let rows_after: Vec<Vec<Row>> = ids.iter().map(|block| rig.all_rows(*block)).collect();
    assert_eq!(rows_after, rows_before);
    let second = after[4].command.clone().expect("command metadata");
    assert_eq!(second.command.map(|text| text.value), Some("false".to_owned()));
    assert_eq!(second.exit.map(|exit| exit.value), Some(ExitInfo::Code(1)));
    let running = after[7].command.clone().expect("command metadata");
    assert_eq!(running.command.map(|text| text.value), Some("sleep 9".to_owned()));
    assert_eq!(running.exit.map(|exit| exit.value), Some(ExitInfo::Unknown));
    assert_eq!(rig.texts(id(9)), ["partial"]);

    // Later payloads are rejected, even ones that would verify: nothing is opened by them,
    // and the session goes on without integration.
    rig.feed([v("P"), "$ ".into(), v("X;rm -rf"), "out\r\n".into(), v("E;0"), v("!")].concat());
    let rejected = EventKind::Diagnostic(EngineDiagnostic::PrivateMarkerRejected);
    assert!(!opened_verified(&rig.events));
    let events = rig.take_structural();
    assert_eq!(events.iter().filter(|kind| **kind == rejected).count(), 4);
    assert!(
        !events.iter().any(|kind| matches!(kind, EventKind::VerificationLost { .. })),
        "reported once"
    );
    assert_eq!(rig.kinds()[9..], [GenericOutput]);
    assert_eq!(rig.texts(id(10)), ["$ out", ""]);

    // Open-channel markers still form contexts, unverified as always.
    rig.feed([o("A"), "% ".into(), o("C"), "x\r\n".into(), o("D;0")].concat());
    assert_eq!(rig.kinds()[10..], [Prompt, Command, TerminalOutput]);
    // And so does the full sequence of a shell that reports on the open channel only.
    let report =
        [o("A"), "% ".into(), o("B"), "ls".into(), o("C"), "y\r\n".into(), o("D;2")].concat();
    rig.feed(report);
    assert_eq!(rig.kinds()[13..], [Prompt, Command, TerminalOutput]);
    assert!(!rig.engine.document().blocks().any(any_verified), "nothing is verified any more");
    assert!(!opened_verified(&rig.events), "and nothing is reported as verified");
}

#[test]
fn after_an_invalid_hello_the_open_channel_still_forms_unverified_contexts() {
    // A shell whose script could not make a nonce spends the token on a hello without one
    // and reports on the open channel from then on (ADR-008 Amendment B).
    let verifier = |_: &str| Verification::Poisoned(VerificationLoss::InvalidHello);
    let mut rig = Rig::with_verifier(config(40, 6), Box::new(verifier));
    rig.feed(v("H;sh;1"));
    assert_eq!(
        rig.take(),
        [EventKind::VerificationLost { reason: VerificationLoss::InvalidHello }]
    );
    rig.feed("\x1b]7;file://host/home/me\x1b\\");
    let stream = [
        o("A"),
        "% ".into(),
        o("B"),
        "make".into(),
        o("C"),
        "\r\nbuilt\r\n".into(),
        o("D;2"),
        o("A"),
        "% ".into(),
    ]
    .concat();
    rig.feed(stream);
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);
    assert_eq!(rig.texts(id(1)), ["% make"]);
    assert_eq!(rig.texts(id(3)), ["", "built"]);
    assert_eq!(rig.entry(id(2)).envelope.lifecycle, BlockLifecycle::Finished);
    let command = rig.entry(id(2)).command.clone().expect("command metadata");
    let exit = command.exit.expect("an end");
    assert_eq!((exit.value, exit.trust), (ExitInfo::Code(2), Trust::Unverified));
    let cwd = rig.engine.cwd().expect("a cwd");
    assert_eq!((cwd.value, cwd.trust), ("/home/me", Trust::Unverified));
    assert_eq!(rig.engine.segmentation().phase, SegPhase::PromptStart);
    assert!(!rig.engine.document().blocks().any(any_verified));
    assert!(!opened_verified(&rig.events));
    assert_eq!(desyncs(&rig.events), []);
    let events = rig.take_structural();
    assert!(!events.iter().any(|kind| matches!(kind, EventKind::VerificationLost { .. })));
}

#[test]
fn a_revoked_verifier_ends_verification_and_keeps_the_labels_given_so_far() {
    // The session host withdrew the authenticator (the shell exited): what was verified
    // until then stays labelled; nothing is verified from then on.
    let mut calls = 0;
    let verifier = move |payload: &str| {
        calls += 1;
        if calls == 7 {
            Verification::Poisoned(VerificationLoss::Revoked)
        } else {
            fake_verifier(payload)
        }
    };
    let mut rig = Rig::with_verifier(config(40, 6), Box::new(verifier));
    rig.feed(v("W;/home/me"));
    rig.feed([v("P"), "$ ".into(), v("X;ls"), "a\r\n".into(), v("E;0")].concat());
    rig.feed([v("P"), "$ ".into(), v("X;sleep 9"), "partial".into()].concat());
    let command = [Prompt, Command, TerminalOutput];
    assert_eq!(rig.kinds(), [command, command].concat());
    let before: Vec<BlockEntry> = rig.engine.document().blocks().cloned().collect();
    assert!(before.iter().all(|entry| entry.envelope.trust == Trust::Verified));
    rig.take();

    rig.feed(v("E;0"));
    assert_eq!(
        rig.take_structural(),
        [
            EventKind::VerificationLost { reason: VerificationLoss::Revoked },
            EventKind::BlockClosed { id: id(6), lifecycle: BlockLifecycle::Interrupted },
            EventKind::BlockMetaChanged { id: id(5) },
            EventKind::BlockClosed { id: id(5), lifecycle: BlockLifecycle::Interrupted },
            EventKind::CwdChanged,
        ],
        "the payload that met the revoked verifier ends nothing by itself"
    );
    let after: Vec<BlockEntry> = rig.engine.document().blocks().cloned().collect();
    assert_eq!(after[..4], before[..4], "closed blocks are untouched, labels included");
    assert!(after.iter().all(|entry| entry.envelope.trust == Trust::Verified));
    let first = after[1].command.clone().expect("command metadata");
    assert_eq!(
        first.exit.map(|exit| (exit.value, exit.trust)),
        Some((ExitInfo::Code(0), Trust::Verified))
    );
    let running = after[4].command.clone().expect("command metadata");
    assert_eq!(running.command.map(|text| text.trust), Some(Trust::Verified));
    assert_eq!(
        running.exit.map(|exit| (exit.value, exit.trust)),
        Some((ExitInfo::Unknown, Trust::Unverified)),
        "nobody verified how it ended"
    );

    // No further verification: payloads that would verify are rejected.
    rig.feed([v("P"), "$ ".into(), v("X;id"), "out\r\n".into(), v("E;0")].concat());
    let rejected = EventKind::Diagnostic(EngineDiagnostic::PrivateMarkerRejected);
    let events = rig.take_structural();
    assert_eq!(events.iter().filter(|kind| **kind == rejected).count(), 3);
    assert!(!events.iter().any(|kind| matches!(kind, EventKind::VerificationLost { .. })));
    assert_eq!(rig.kinds()[6..], [GenericOutput]);
    assert_eq!(rig.entry(id(7)).envelope.trust, Trust::Unverified);
}

#[test]
fn a_revoked_verifier_during_the_alt_screen_keeps_the_working_directory_label() {
    let mut calls = 0;
    let verifier = move |payload: &str| {
        calls += 1;
        if calls == 4 {
            Verification::Poisoned(VerificationLoss::Revoked)
        } else {
            fake_verifier(payload)
        }
    };
    let mut rig = Rig::with_verifier(config(40, 6), Box::new(verifier));
    rig.feed([v("P"), v("W;/w"), "$ ".into(), v("X;vi"), "\x1b[?1049hTUI".into()].concat());
    rig.take();
    rig.feed(v("E;0"));
    assert_eq!(
        rig.take_structural(),
        [EventKind::VerificationLost { reason: VerificationLoss::Revoked }]
    );
    assert_eq!(rig.engine.cwd().map(|cwd| (cwd.value, cwd.trust)), Some(("/w", Trust::Verified)));
    assert!(rig.engine.document().blocks().all(|entry| entry.envelope.trust == Trust::Verified));
    rig.feed("\x1b[?1049l");
    assert_eq!(rig.engine.cwd(), None);
    assert_eq!(rig.entry(id(2)).envelope.lifecycle, BlockLifecycle::Interrupted);
    assert_eq!(rig.entry(id(2)).envelope.trust, Trust::Verified);
}

#[test]
fn a_character_cut_off_by_the_marker_that_loses_verification_opens_nothing_verified() {
    // The verifier gives up while the stream is inside a character. A marker cuts a
    // character off (the scanner puts a CAN in its place), so the shell contexts end right
    // there, and what follows goes to an unverified block of a session without integration.
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;ls"), "a\r\n".into(), v("E;0")].concat());
    rig.feed(b"\xe2\x82");
    rig.feed(v("!"));
    assert_eq!(rig.engine.segmentation().phase, SegPhase::NotIntegrated);
    rig.take();
    rig.feed(b"\xacs");
    assert!(!opened_verified(&rig.events));
    assert!(!rig.engine.document().blocks().any(any_verified));
    let last = rig.engine.document().blocks().last().expect("a block");
    assert_eq!(last.envelope.kind, GenericOutput);
    let last = last.envelope.id;
    assert_eq!(rig.texts(last), ["\u{fffd}s"], "the rest of the character is no character");
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn verification_lost_during_the_alt_screen_ends_the_contexts_when_it_is_left() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;vi"), "\x1b[?1049hTUI".into()].concat());
    rig.take();
    rig.feed(v("!"));
    assert_eq!(
        rig.take_structural(),
        [EventKind::VerificationLost { reason: VerificationLoss::InvalidHello }]
    );
    assert!(rig.engine.alt_screen_rows().is_some(), "the program keeps its screen");
    assert!(
        !rig.engine.document().blocks().any(any_verified),
        "the labels are gone at once, also those of the command that is still running"
    );
    rig.feed(v("E;0"));
    assert_eq!(rig.entry(id(2)).envelope.lifecycle, BlockLifecycle::Active, "rejected");
    rig.take();
    rig.feed("\x1b[?1049l");
    assert_eq!(
        rig.take_structural(),
        [
            EventKind::AltScreen { active: false },
            EventKind::BlockClosed { id: id(3), lifecycle: BlockLifecycle::Interrupted },
            EventKind::BlockMetaChanged { id: id(2) },
            EventKind::BlockClosed { id: id(2), lifecycle: BlockLifecycle::Interrupted },
        ]
    );
    rig.feed("after");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, GenericOutput]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn verification_lost_during_the_alt_screen_withdraws_the_working_directory_label_at_once() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), v("W;/w"), "$ ".into(), v("X;vi"), "\x1b[?1049hTUI".into()].concat());
    assert_eq!(rig.engine.cwd().map(|cwd| (cwd.value, cwd.trust)), Some(("/w", Trust::Verified)));
    rig.take();
    rig.feed(v("!"));
    assert_eq!(
        rig.take_structural(),
        [EventKind::VerificationLost { reason: VerificationLoss::InvalidHello }],
        "the event says that every label is gone; the directory itself did not change"
    );
    assert_eq!(rig.engine.cwd().map(|cwd| (cwd.value, cwd.trust)), Some(("/w", Trust::Unverified)));
    rig.feed("more");
    assert_eq!(rig.take_structural(), []);
    // Markers that arrive now find the same directory: its label went with the event above
    // and is not reported a second time.
    rig.feed([v("E;0"), o("D;0"), "\x1b]7;file://host/w\x1b\\".into()].concat());
    assert!(!rig.take_structural().contains(&EventKind::CwdChanged));
    rig.feed("\x1b[?1049l");
    assert_eq!(rig.take_structural().last(), Some(&EventKind::CwdChanged));
    assert_eq!(rig.engine.cwd(), None);
    assert!(!rig.engine.document().blocks().any(any_verified));
}

// ---- 14. query replies -------------------------------------------------------------------

#[test]
fn query_replies_come_in_order_and_never_echo_program_text() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;probe")].concat());
    // CPR on the block's own screen (spec §5.5 item 1), DA1, CPR again after output.
    rig.feed("\x1b[6n\x1b[cab\r\ncd\x1b[6n");
    let replies = String::from_utf8(std::mem::take(&mut rig.replies)).expect("ASCII replies");
    let da1_end = replies.find('c').expect("a DA1 reply") + 1;
    let (cpr, rest) = replies.split_at(6);
    assert_eq!(cpr, "\x1b[1;1R", "the cursor report is relative to the block's screen");
    let (da1, cpr) = rest.split_at(da1_end - 6);
    assert!(da1.starts_with("\x1b[?") && da1.ends_with('c'), "DA1 {da1:?}");
    assert_eq!(cpr, "\x1b[2;3R");

    // A title report would put program-chosen text into the input stream (spec §13.2).
    rig.feed("\x1b]0;$(reboot)\x07\x1b[21t\x1b[20t\x1b]52;c;?\x07");
    assert_eq!(rig.replies, b"");
    assert_eq!(rig.engine.title(), Some("$(reboot)"));

    // Replies are returned by the call that consumed the query, also for a small step.
    let mut small = Rig::with_config(EngineConfig { max_bytes_per_step: 3, ..config(40, 6) });
    let mut replies = Vec::new();
    let stream: &[u8] = b"ab\x1b[6ncd\x1b[6n";
    let (mut consumed, mut calls) = (0, 0);
    while consumed < stream.len() {
        let used = small.engine.feed(&stream[consumed..], T0, &mut small.events, &mut replies);
        assert!((1..=3).contains(&used));
        consumed += used;
        calls += 1;
        // The queries end at bytes 6 and 12; how many bytes a call takes is the budget's
        // business (looking at the screen for the first character costs units too).
        let answered = usize::from(consumed >= 6) + usize::from(consumed >= 12);
        assert_eq!(replies.len(), 6 * answered, "after {consumed} bytes");
    }
    assert_eq!(replies, b"\x1b[1;3R\x1b[1;5R");
    assert!(calls >= 4, "a budget of three units cannot take the twelve bytes in fewer calls");
}

// ---- more behaviour ----------------------------------------------------------------------

/// A store that records how many rows it held at each `seal`.
#[derive(Default)]
struct SealRecording {
    rows: SimpleRowStore,
    sealed_at: Vec<usize>,
}

impl RowStore for SealRecording {
    fn append(&mut self, cols: u16, rows: Vec<Row>) {
        self.rows.append(cols, rows);
    }

    fn clear(&mut self) {
        self.rows.clear();
    }

    fn seal(&mut self) {
        self.sealed_at.push(self.rows.as_slice().len());
    }

    fn line_count(&self) -> u64 {
        self.rows.line_count()
    }

    fn row_count(&mut self, cols: u16) -> u64 {
        self.rows.row_count(cols)
    }

    fn rows(&mut self, cols: u16, first: u64, max: u32) -> Vec<Row> {
        self.rows.rows(cols, first, max)
    }

    fn bytes(&self) -> usize {
        self.rows.bytes()
    }
}

#[test]
fn a_store_is_sealed_when_its_screen_is_discarded_and_when_its_block_closes() {
    let mut engine: SessionEngine<AlacrittyScreen, SealRecording> = SessionEngine::new(
        ResourceId::new(),
        DocumentId::new(),
        config(10, 3),
        Box::new(fake_verifier),
        sequential_ids(),
    )
    .expect("a screen");
    let (mut events, mut replies) = (Vec::new(), Vec::new());
    let mut feed = |engine: &mut SessionEngine<AlacrittyScreen, SealRecording>, text: String| {
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            let used = engine.feed(rest, T0, &mut events, &mut replies);
            rest = &rest[used..];
        }
    };
    feed(&mut engine, [v("P"), "$ ".into(), v("X;cat")].concat());
    let (prompt, output) = (id(1), id(3));
    assert_eq!(engine.store(prompt).expect("history").sealed_at, [1], "at the hand-over");

    // The first half of a wrapped line scrolls into history; its second half is on screen.
    feed(&mut engine, "abcdefghijklmno\r\nx\r\ny".into());
    let store = engine.store(output).expect("history");
    assert!(store.rows.as_slice()[0].wrapped, "the line is open in the store");
    assert_eq!(store.sealed_at, [0usize; 0]);
    // ED 2 discards the second half: the store must not join later rows to the first.
    feed(&mut engine, "\x1b[2Jz\r\n".into());
    assert_eq!(engine.store(output).expect("history").sealed_at, [1]);
    feed(&mut engine, v("E;0"));
    let store = engine.store(output).expect("history");
    assert_eq!(store.sealed_at, [1, 4], "and when the block closes");
    assert!(!store.rows.as_slice()[3].wrapped);
}

#[test]
fn rows_reach_the_store_with_the_screens_wrap_flags_and_a_closed_last_line() {
    let mut rig = Rig::new(10, 3);
    rig.feed([v("P"), "$ ".into(), v("X;cat")].concat());
    let output = id(3);
    // A 25-character line wraps twice; three more lines push it off the screen.
    rig.feed("abcdefghijklmnopqrstuvwxy\r\none\r\ntwo\r\n");
    let stored: Vec<(String, bool)> = rig
        .engine
        .store(output)
        .expect("history")
        .as_slice()
        .iter()
        .map(|row| (row.text.clone(), row.wrapped))
        .collect();
    assert_eq!(
        stored,
        [
            ("abcdefghij".to_owned(), true),
            ("klmnopqrst".to_owned(), true),
            ("uvwxy".to_owned(), false)
        ]
    );
    // The block ends with a row that is full and soft-wrapped on the screen, but whose
    // continuation was erased: its line must not stay open in the store.
    rig.feed("0123456789X\x08 \x08");
    assert!(rig.all_rows(output).iter().any(|row| row.text == "0123456789" && row.wrapped));
    rig.feed(v("E;0"));
    let last = rig.engine.store(output).expect("history").as_slice().last().cloned();
    assert_eq!(last.map(|row| (row.text, row.wrapped)), Some(("0123456789".to_owned(), false)));
}

#[test]
fn bytes_that_show_nothing_open_no_block() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;true"), v("E;0")].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    // What a shell sends between a command's end and its next prompt: bracketed paste, the
    // title, a colour reset, a bell. None of it is visible, so no `GenericOutput` block.
    rig.feed("\x1b[?2004h\x1b]0;~/src\x07\x1b[m\x07\x1b[?25h");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    assert!(rig.engine.modes().bracketed_paste, "the bytes took effect all the same");
    assert_eq!(rig.engine.title(), Some("~/src"));
    assert!(rig.take().contains(&EventKind::Bell));
    // A prompt that sets modes only leaves no block either (ADR-021 §5).
    rig.feed([v("P"), "\x1b[?2004h".into(), v("X;true"), v("E;0")].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Command, TerminalOutput]);
    // A stray line between commands is output and gets its block, with the silent bytes
    // before it counted in.
    rig.feed("\x1b[1mjob done\r\n");
    assert_eq!(rig.kinds()[5], GenericOutput);
    assert_eq!(rig.entry(id(6)).output_bytes, 14);
    // Inside an open region every byte is counted.
    rig.feed([v("P"), "$ ".into(), "\x1b[?25l\x1b[?25h".into()].concat());
    assert_eq!(rig.entry(id(7)).output_bytes, 14);
}

#[test]
fn cursor_movement_alone_opens_no_block_and_the_next_region_starts_clean() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;true"), v("E;0")].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    // A prompt redraw that only moves the cursor and erases: nothing to show, so no block.
    rig.feed("\r\x1b[K\x1b[3B\x1b[10C\x1b[A\n\x1b[J\x08\t");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    // Restoring the cursor, origin mode, and column mode move the cursor or erase.
    rig.feed("\x1b[4;7H\x1b[?1048h\x1b[H\x1b[?1048l\x1b[2;3r\x1b[?6h");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput]);
    // The next region still starts at the top left of a clean screen.
    rig.feed([v("P"), "$ ".into()].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt]);
    assert_eq!(rig.texts(id(4)), ["$"]);
    let (block, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row, cursor.row, cursor.col), (id(4), 0, 0, 2));

    // Cursor movement before the first character of a region is in effect for it.
    rig.feed([v("X;true"), v("E;0"), "\r\n\x1b[5C".into()].concat());
    assert_eq!(rig.kinds().len(), 6, "no block yet");
    rig.feed("x");
    assert_eq!(rig.kinds()[6], GenericOutput);
    assert_eq!(rig.texts(id(7)), ["", "     x"]);
    assert_eq!(rig.entry(id(7)).output_bytes, 7, "the bytes before it are counted with it");

    // A command region that saw only cursor movement leaves no trace on the next region.
    rig.feed([v("P"), v("X;tput cup"), "\x1b[4;9H".into(), v("E;0"), v("P"), "$ ".into()].concat());
    let prompt = rig.engine.document().blocks().last().expect("a block").envelope.id;
    assert_eq!(rig.texts(prompt), ["$"]);
    assert_eq!(rig.engine.cursor().map(|(_, row, cursor)| (row, cursor.col)), Some((0, 2)));
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_region_reports_its_cursor_row_as_soon_as_it_owns_the_screen() {
    // A command's output region opens with the command, before any byte: its one row, where
    // the cursor is, must be hinted, or a client would not know it exists.
    let mut rig = Rig::new(40, 6);
    rig.feed([o("A"), o("C")].concat());
    let (command, output) = (id(1), id(2));
    assert_eq!(
        rig.take(),
        [
            opened(command, Command, None, Trust::Unverified),
            opened(output, TerminalOutput, Some(command), Trust::Unverified),
            rows_changed(output, 0, 1),
        ]
    );
    assert_eq!(rig.texts(output), [""]);
    assert_eq!(rig.engine.cursor().map(|(block, row, _)| (block, row)), Some((output, 0)));
}

#[test]
fn without_integration_blank_lines_alone_open_no_block() {
    let mut rig = Rig::new(40, 6);
    rig.feed("\r\n\r\n");
    assert_eq!(rig.kinds(), [BlockKind::Prompt; 0]);
    // Blanks in the default colours leave no cell that shows either.
    rig.feed("   \t  ");
    assert_eq!(rig.kinds(), [BlockKind::Prompt; 0]);
    rig.feed("x");
    assert_eq!(rig.kinds(), [GenericOutput]);
    assert_eq!(rig.texts(id(1)), ["", "", "          x"], "what came before is in effect");
    assert_eq!(rig.entry(id(1)).output_bytes, 4 + 6 + 1);

    // A blank that shows opens a region: underlined, or on a background colour.
    for shown in ["\x1b[4m ", "\x1b[44m ", "\x1b[7m "] {
        let mut rig = Rig::new(40, 6);
        rig.feed(shown);
        assert_eq!(rig.kinds(), [GenericOutput], "{shown:?}");
    }
}

#[test]
fn the_saved_cursor_of_a_new_region_is_its_top_left_corner() {
    // The clean ends with DECSC, so `ESC 8` cannot jump to a position of the old region. The
    // slot holds the pen in force at the boundary (here red), as ADR-022 says.
    let mut rig = Rig::new(40, 6);
    rig.feed(
        [v("P"), "$ ".into(), v("X;one"), "\r\n\r\n   \x1b7saved here\x1b[31m".into(), v("E;0")]
            .concat(),
    );
    rig.feed([v("P"), "$ ".into(), v("X;two"), "\x1b[32mab\x1b8Z".into()].concat());
    let output = id(6);
    assert_eq!(rig.texts(output), ["Zb"]);
    let rows = rig.all_rows(output);
    let styles: Vec<(&str, Color)> =
        rows[0].styled().map(|(text, style)| (text, style.fg)).collect();
    assert_eq!(
        styles,
        [("Z", Color::Indexed(1)), ("b", Color::Indexed(2))],
        "the restore brought back the boundary pen, not the pen of the old region's save"
    );
    // A region that saves for itself gets its own position and pen back.
    rig.feed("\r\n\x1b[34m12\x1b7\x1b[35m345\x1b8X");
    assert_eq!(rig.texts(output), ["Zb", "12X45"]);
    let rows = rig.all_rows(output);
    let styles: Vec<(&str, Color)> =
        rows[1].styled().map(|(text, style)| (text, style.fg)).collect();
    assert_eq!(styles, [("12X", Color::Indexed(4)), ("45", Color::Indexed(5))]);
}

#[test]
fn a_bar_of_background_colour_is_output_and_opens_a_region() {
    // Integrated: between two prompts a program paints a full-width bar with an erase.
    let mut rig = Rig::new(20, 4);
    rig.feed([v("P"), "$ ".into(), v("X;true"), v("E;0")].concat());
    rig.feed("\x1b[44m\x1b[K\x1b[m\r\n");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, GenericOutput]);
    let bar = id(4);
    rig.feed([v("P"), "$ ".into()].concat());
    let rows = rig.all_rows(bar);
    assert_eq!(rows.len(), 1, "the bar and nothing else");
    assert_eq!(rows[0].cells(), 20, "full width");
    assert_eq!(rows[0].text.trim(), "", "no character");
    assert!(rows[0].styled().all(|(_, style)| style.bg == Color::Indexed(4)));
    assert_eq!(rig.entry(bar).output_bytes, 5 + 3 + 3 + 2, "with the bytes around it");
    assert_eq!(rig.texts(id(5)), ["$"], "and the prompt after it starts clean");

    // The same erases with the default background show nothing and open nothing, also
    // right after the pen had a colour.
    rig.feed(
        [v("X;true"), v("E;0"), "\x1b[44m\x1b[m\x1b[K\x1b[2K\x1b[J\x1b[5X\r\n".into()].concat(),
    );
    assert_eq!(rig.kinds().len(), 7, "{:?}", rig.kinds());

    // A scroll paints too: the rows that come in at the bottom have the pen's background.
    rig.feed("\x1b[41m\n\n\n\n\n");
    assert_eq!(rig.kinds()[7], GenericOutput);
    rig.feed(["\x1b[m".to_owned(), v("P"), "$ ".into()].concat());
    let painted = rig.all_rows(id(8));
    assert!(painted.iter().any(|row| row.styled().any(|(_, style)| style.bg == Color::Indexed(1))));

    // Not integrated: a bar is the first thing the session shows.
    let mut rig = Rig::new(20, 4);
    rig.feed("\x1b[?25l\x1b[42m\x1b[2K");
    assert_eq!(rig.kinds(), [GenericOutput]);
    assert_eq!(rig.all_rows(id(1))[0].cells(), 20);
    // Erasing the whole display with a background colour paints every row.
    let mut rig = Rig::new(6, 3);
    rig.feed("\x1b[45m\x1b[2J\x1b[m");
    assert_eq!(rig.kinds(), [GenericOutput]);
    let rows = rig.all_rows(id(1));
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.cells() == 6));
    // With the default pen the same sequences leave the session without a block.
    let mut rig = Rig::new(6, 3);
    rig.feed("\x1b[2J\x1b[K\n\n\n\n\x1b[3S");
    assert_eq!(rig.kinds(), [BlockKind::Prompt; 0]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_reset_on_the_alt_screen_keeps_the_rows_that_had_left_the_shrunken_primary_grid() {
    // Review round 2, item 9. The primary grid holds l1..l5 and the cursor row when the alt
    // screen starts; the PTY shrinks to three rows, so l1..l3 leave the grid.
    let lines: String = (0..6).map(|n| format!("l{n}\r\n")).collect();
    let mut rig = Rig::new(20, 6);
    rig.feed([v("P"), "$ ".into(), v("X;cat"), lines.clone()].concat());
    let output = id(3);
    rig.feed("\x1b[?1049hTUI");
    rig.engine.resize(20, 3, rig.now, &mut rig.events);
    rig.feed("\x1bc");
    assert_eq!(rig.engine.alt_screen_rows(), None, "the reset ended the alt screen");
    // The command goes on: the reset erased what was visible (l4, l5), as ED 2 would have;
    // what had scrolled off stays.
    assert_eq!(rig.texts(output), ["l0", "l1", "l2", "l3", ""]);
    rig.feed(["end\r\n".to_owned(), v("E;0")].concat());
    assert_eq!(rig.texts(output), ["l0", "l1", "l2", "l3", "end"]);

    // Without integration the reset closes the block, which keeps all it had.
    let mut rig = Rig::new(20, 6);
    rig.feed(&lines);
    rig.feed("\x1b[?1049hTUI");
    rig.engine.resize(20, 3, rig.now, &mut rig.events);
    rig.feed("\x1bcnext");
    assert_eq!(rig.texts(id(1)), ["l0", "l1", "l2", "l3", "l4", "l5"]);
    assert_eq!(rig.texts(id(2)), ["next"]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn rep_after_a_boundary_repeats_the_previous_regions_character_known_difference() {
    // The VT library never forgets the last printed character, and no sequence clears it
    // (module documentation, "Known difference: REP"). This pins what happens.
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;one"), "q".into(), v("E;0")].concat());
    rig.feed([v("P"), v("X;two"), "\x1b[3b".into()].concat());
    assert_eq!(rig.texts(id(5)), ["qqq"]);
}

#[test]
fn a_nested_shell_gets_its_own_screens_under_the_outer_command() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;ssh box"), "Last login: today\r\n".into()].concat());
    let (outer_command, outer_output) = (id(2), id(3));
    // The remote shell reports on the open channel with its own `aid`.
    rig.feed([o("A;aid=4242"), "box$ ".into(), o("B;aid=4242"), "ls\r\n".into()].concat());
    assert_eq!(rig.stored(outer_output), ["Last login: today"], "the outer rows are stored");
    let inner_prompt = id(4);
    assert_eq!(rig.texts(inner_prompt), ["box$ ls", ""]);
    assert_eq!(rig.entry(inner_prompt).envelope.parent, Some(outer_command));
    assert_eq!(rig.entry(inner_prompt).envelope.trust, Trust::Unverified);
    assert_eq!(rig.entry(outer_output).envelope.lifecycle, BlockLifecycle::Active);

    rig.feed([o("C;aid=4242"), "file\r\n".into(), o("D;0;aid=4242"), "logout\r\n".into()].concat());
    rig.feed(v("E;0"));
    assert_eq!(
        rig.kinds(),
        [Prompt, Command, TerminalOutput, Prompt, Command, TerminalOutput, GenericOutput]
    );
    assert_eq!(rig.texts(id(6)), ["file"]);
    assert_eq!(rig.texts(id(7)), ["logout"]);
    assert_eq!(rig.texts(outer_output), ["Last login: today"]);
    assert!(rig.engine.document().blocks().all(|entry| entry.envelope.lifecycle.is_closed()));
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn a_prompt_level_shell_gets_command_blocks_with_exit_unknown() {
    // cmd.exe: its `PROMPT` string sends `D`, `A`, the cwd, the prompt text, and a `B` that
    // declares the shell prompt-level with `level=prompt` (ADR-021 §2, ADR-008 Amendment A).
    // It never sends `C`.
    let prompt = |cwd: &str| {
        [o("D"), o("A"), format!("\x1b]9;9;{cwd}\x1b\\"), format!("{cwd}>"), o("B;level=prompt")]
            .concat()
    };
    let mut rig = Rig::new(40, 6);
    rig.feed([prompt("C:\\"), "dir\r\n a.txt\r\n\r\n".into(), prompt("C:\\")].concat());
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt, Command, TerminalOutput]);
    assert_eq!(rig.texts(id(1)), ["C:\\>"]);
    assert_eq!(rig.texts(id(3)), ["dir", " a.txt", ""], "the echoed line and the output");
    let command = rig.entry(id(2)).command.clone().expect("command metadata");
    assert_eq!(command.command, None, "the command text is never inferred");
    let exit = command.exit.expect("an end");
    assert_eq!((exit.value, exit.trust), (ExitInfo::Unknown, Trust::Unverified));
    let cwd = command.cwd.expect("the cwd");
    assert_eq!((cwd.value.as_str(), cwd.trust), ("C:\\", Trust::Unverified));
    assert_eq!(rig.entry(id(5)).envelope.lifecycle, BlockLifecycle::Active);
}

/// Spike A finding 1: the bytes cmd.exe writes for `console-shell`'s `CMD_PROMPT`
/// (`$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$P$G$e]133;B;aid$Qcmd;level$Qprompt$e\`,
/// ADR-008 Amendment A) give command blocks. The undocumented `pl=1` gives none any more.
#[test]
fn the_cmd_prompt_of_adr_008_gives_command_blocks() {
    let prompt = |cwd: &str, level: &str| {
        format!(
            "\x1b]133;D;aid=cmd\x1b\\\x1b]133;A;aid=cmd\x1b\\\x1b]9;9;{cwd}\x1b\\{cwd}>\
             \x1b]133;B;aid=cmd;{level}\x1b\\"
        )
    };
    let mut rig = Rig::new(40, 6);
    rig.feed(
        prompt("C:\\w", "level=prompt") + "echo x\r\nx\r\n\r\n" + &prompt("C:\\w", "level=prompt"),
    );
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, Prompt, Command, TerminalOutput]);
    assert_eq!(rig.texts(id(3)), ["echo x", "x", ""]);
    let command = rig.entry(id(2)).command.clone().expect("command metadata");
    assert_eq!(
        command.exit.map(|exit| (exit.value, exit.trust)),
        Some((ExitInfo::Unknown, Trust::Unverified))
    );
    assert_eq!(rig.entry(id(2)).envelope.trust, Trust::Unverified);
    assert_eq!(desyncs(&rig.events), []);

    // The spelling before the fix declares nothing: the shell context stays at its input,
    // and the command lands in the prompt block (the defect Spike A found, now for `pl=1`).
    let mut rig = Rig::new(40, 6);
    rig.feed(prompt("C:\\w", "pl=1") + "echo x\r\nx\r\n\r\n" + &prompt("C:\\w", "pl=1"));
    assert!(!rig.kinds().contains(&Command), "{:?}", rig.kinds());
}

#[test]
fn a_region_that_gets_output_again_continues_on_a_clean_screen() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into()].concat());
    let outer = id(1);
    // Another shell reports a prompt while the verified shell is at its own: its blocks are
    // siblings, and the outer prompt region stays open underneath (crate docs, rule 7).
    rig.feed([o("A;aid=5"), "sub$ ".into()].concat());
    let inner = id(2);
    assert_eq!(rig.stored(outer), ["$"], "the outer rows were stored at the hand-over");
    assert_eq!(rig.texts(inner), ["sub$"]);
    // The verified shell speaks again: the inner prompt closes and the outer one resumes.
    rig.feed([v("I"), "ls".into()].concat());
    assert_eq!(rig.kinds(), [Prompt, Prompt]);
    assert_eq!(rig.entry(inner).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.entry(outer).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.texts(outer), ["$", "ls"], "history, then the fresh screen");
    let (block, row, cursor) = rig.engine.cursor().expect("a cursor");
    assert_eq!((block, row, cursor.col), (outer, 1, 2));
    assert_eq!(rig.texts(inner), ["sub$"]);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn titles_working_directories_and_notifications_are_reported() {
    let mut rig = Rig::new(40, 6);
    rig.feed("\x1b]2;  My\x01 Title \x1b\\");
    assert_eq!(rig.take(), [EventKind::TitleChanged]);
    assert_eq!(rig.engine.title(), Some("My Title"));

    // OSC 7 and OSC 9;9 report the working directory, unverified.
    rig.feed("\x1b]7;file://box/home/me/my%20dir\x07");
    assert_eq!(rig.take(), [EventKind::CwdChanged]);
    let cwd = rig.engine.cwd().expect("a cwd");
    assert_eq!((cwd.value, cwd.trust), ("/home/me/my dir", Trust::Unverified));
    rig.feed("\x1b]9;9;\"C:\\Program Files\"\x1b\\");
    assert_eq!(rig.take(), [EventKind::CwdChanged]);
    assert_eq!(rig.engine.cwd().map(|cwd| cwd.value), Some("C:\\Program Files"));
    rig.feed("\x1b]9;9;\"C:\\Program Files\"\x1b\\");
    assert_eq!(rig.take(), [], "the same directory again is no change");

    // Notifications, progress, and the bell are surfaced, not dropped.
    rig.feed("\x1b]9;Build finished\x07\x1b]777;notify;CI;green\x07\x1b]9;4;1;40\x07\x07");
    assert_eq!(
        rig.take(),
        [
            EventKind::Notification { title: None, body: "Build finished".to_owned() },
            EventKind::Notification { title: Some("CI".to_owned()), body: "green".to_owned() },
            EventKind::Progress { state: 1, percent: Some(40) },
            EventKind::Bell,
        ]
    );
    // Sequences the engine has no use for are reported once each, and oversized ones too.
    let long = format!("\x1b]133;A;{}\x07", "x".repeat(5_000));
    rig.feed(
        [
            "\x1b]133;L\x07\x1b]9;7;calc.exe\x07\x1b_Gf=24;AAAA\x1b\\\x1b]7;nonsense\x07"
                .to_owned(),
            long,
        ]
        .concat(),
    );
    let ignored = |source| EventKind::Diagnostic(EngineDiagnostic::MarkerIgnored { source });
    assert_eq!(
        rig.take(),
        [
            ignored(MarkerSource::Osc(133)),
            ignored(MarkerSource::Osc(9)),
            ignored(MarkerSource::Apc),
            ignored(MarkerSource::Osc(7)),
            EventKind::Diagnostic(EngineDiagnostic::MarkerOversized {
                source: MarkerSource::Osc(133),
                dropped: 5_009,
            }),
        ]
    );
    assert_eq!(rig.kinds(), [BlockKind::Prompt; 0], "none of this is output");
    // A marker out of order is a debug note from segmentation.
    rig.feed(o("C"));
    assert_eq!(
        rig.take(),
        [EventKind::Diagnostic(EngineDiagnostic::Segmentation(SegDiagnostic::MarkerIgnored {
            marker: MarkerTag::OutputStart,
            reason: IgnoreReason::NoPrompt,
            phase: SegPhase::NotIntegrated,
        }))]
    );
}

#[test]
fn a_reset_is_a_clear_and_forgets_the_title() {
    let mut rig = Rig::new(40, 6);
    rig.feed(
        [v("P"), "$ ".into(), v("X;reset"), "\x1b]0;busy\x07junk\r\n\x1b[?2004h".into()].concat(),
    );
    rig.take();
    rig.feed("\x1bc");
    assert_eq!(rig.engine.title(), None);
    assert!(!rig.engine.modes().bracketed_paste);
    assert_eq!(rig.texts(id(3)), [""], "the screen was reset");
    rig.feed([v("E;0"), v("P"), "$ ".into()].concat());
    let events = rig.take_structural();
    assert!(events.contains(&EventKind::TitleChanged));
    assert!(events.contains(&EventKind::ScrollBlockToTop { id: id(4) }), "like `clear`");
    assert_eq!(rig.texts(id(4)), ["$"]);

    // Without integration the block before the reset keeps its rows.
    let mut rig = Rig::new(40, 6);
    rig.feed("before\r\n\x1bcafter");
    assert_eq!(rig.kinds(), [GenericOutput, GenericOutput]);
    assert_eq!(rig.texts(id(1)), ["before"]);
    assert_eq!(rig.texts(id(2)), ["after"]);
    // Also when the reset happens on the alt screen, which it ends.
    let mut rig = Rig::new(40, 6);
    rig.feed("kept\r\n\x1b[?1049hfull\x1bcafter");
    assert_eq!(rig.texts(id(1)), ["kept"]);
    assert_eq!(rig.texts(id(2)), ["after"]);
    assert_eq!(rig.engine.alt_screen_rows(), None);
    assert_eq!(desyncs(&rig.events), []);
}

#[test]
fn the_end_of_the_session_closes_everything_and_drops_no_byte() {
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;vi"), "x\r\n\x1b[?1049hTUI".into()].concat());
    // The stream ends inside a marker sequence and on the alt screen.
    rig.feed("\x1b[?1049lbye\x1b]133;D;0");
    rig.take();
    rig.end();
    let events = rig.take_structural();
    assert_eq!(
        events,
        [
            EventKind::BlockClosed { id: id(3), lifecycle: BlockLifecycle::Interrupted },
            EventKind::BlockMetaChanged { id: id(2) },
            EventKind::BlockClosed { id: id(2), lifecycle: BlockLifecycle::Interrupted },
        ]
    );
    assert_eq!(rig.texts(id(3)), ["x", "bye"]);
    // The cut-off marker's nine bytes were not dropped: they went to the screen as output.
    assert_eq!(rig.entry(id(3)).output_bytes, 3 + 8 + 3 + 9);
    assert_eq!(
        rig.entry(id(2)).command.clone().and_then(|c| c.exit).map(|e| e.value),
        Some(ExitInfo::Unknown)
    );
    assert_eq!(rig.engine.next_deadline(), None);

    // On the alt screen at the end: it ends too, and late output still finds a clean screen.
    let mut rig = Rig::new(40, 6);
    rig.feed([v("P"), "$ ".into(), v("X;vi"), "\x1b[?1049hTUI \x1b[?2026h".into()].concat());
    rig.end();
    assert!(rig.take().contains(&EventKind::AltScreen { active: false }));
    assert_eq!(rig.engine.alt_screen_rows(), None);
    assert!(!rig.engine.modes().alt_screen);
    rig.feed("late");
    assert_eq!(rig.kinds(), [Prompt, Command, TerminalOutput, GenericOutput]);
    assert_eq!(rig.texts(id(4)), ["late"]);
    assert_eq!(desyncs(&rig.events), []);
}

/// What one `feed` call may use beyond its budget, in work units: the one sequence of its
/// last piece. Seven grid units, the characters one REP repeats, and the rows one sequence
/// can scroll off (module documentation, "Bounds").
fn overshoot(cols: u16, rows: u16) -> usize {
    let (cols, rows) = (usize::from(cols), usize::from(rows));
    let grid = cols * rows / 16 + 64;
    let row = cols / 16 + 1;
    7 * grid + 65_535 + (131_070 / cols + 1 + rows) * row + 1
}

#[test]
fn one_feed_call_does_bounded_work() {
    // Plain text: a call stops when its budget is used, counting the rows that scroll off.
    let budget = 2_500;
    let mut rig = Rig::with_config(EngineConfig { max_bytes_per_step: budget, ..config(40, 6) });
    let text = "all work and no play\r\n".repeat(1_000);
    rig.feed(&text);
    assert!(rig.step_range.0 <= budget, "never more bytes than units");
    assert!(rig.step_range.0 >= budget / 2, "most of the budget goes to the bytes");
    // Plain text has no sequence to overshoot with: a piece is cut so that its bytes and the
    // rows they scroll off fit what is left, so a call ends within one byte and its row.
    let per_byte = 1 + 2 * (40 / 16 + 1);
    assert!(rig.most_work >= budget && rig.most_work < budget + per_byte, "{}", rig.most_work);
    assert_eq!(rig.texts(id(1)).len(), 1_001);

    // Hand-overs of the screen cost extra, so a flood of markers yields much earlier.
    let mut rig = Rig::with_config(EngineConfig { max_bytes_per_step: budget, ..config(40, 6) });
    let flood = [o("A"), "x".into(), o("C"), "y".into(), o("D")].concat().repeat(400);
    rig.feed(&flood);
    assert!(rig.step_range.0 <= FEED_SLICE / 2, "{:?}", rig.step_range);
    assert!(rig.most_work <= budget + overshoot(40, 6));
    assert_eq!(rig.kinds().len(), 1_200);
    // Even a budget of nothing makes progress.
    let mut rig = Rig::with_config(EngineConfig { max_bytes_per_step: 0, ..config(40, 6) });
    rig.feed("ab");
    assert_eq!(rig.step_range, (1, 1));
    assert_eq!(rig.texts(id(1)), ["ab"]);
}

#[test]
fn hostile_loops_on_the_largest_screen_stay_within_the_work_bound() {
    // Units are counted, not time: every hand-over, clear, scroll, and grid-wide sequence is
    // charged when it happens, and a call stops as soon as its budget is used.
    let (cols, rows) = (1000, 500);
    let budget = 10_000;
    let bound = budget + overshoot(cols, rows);
    let grid = usize::from(cols) * usize::from(rows) / 16 + 64;
    let command = [v("P"), "$ ".into(), v("X;c")].concat().into_bytes();
    let markers = [o("A"), "x".into(), o("C"), "y".into(), o("D")].concat().into_bytes();
    // (name, stream, grid-wide operations it must be charged for at least)
    let loops: Vec<(&str, Vec<u8>, usize)> = vec![
        ("reset", b"x\x1bc".repeat(8), 8 * 4),
        ("clear in a command", [command.clone(), b"\x1b[2J".repeat(10)].concat(), 10),
        ("clear without integration", b"x\x1b[2J".repeat(8), 8 * 3),
        ("scroll up", b"\x1b[9999S".repeat(10), 10 * 2),
        ("erase and insert", b"\x1b[J\x1b[1J\x1b[99L\x1b[99M".repeat(4), 16),
        ("markers", markers.repeat(5), 5 * 4),
        ("alt screen", [command, b"z\x1b[?1049h\x1b[?1049l".repeat(8)].concat(), 8 * 3),
        ("line feeds", vec![b'\n'; 2_000], 0),
        ("repeat", b"x\x1b[65535b".to_vec(), 0),
    ];
    for (name, stream, grid_operations) in loops {
        let config = EngineConfig { max_bytes_per_step: budget, ..config(cols, rows) };
        let mut rig = Rig::with_config(config);
        let mut rest: &[u8] = &stream;
        let (mut calls, mut total) = (0, 0);
        while !rest.is_empty() {
            let used = rig.engine.feed(rest, T0, &mut rig.events, &mut rig.replies);
            let work = rig.engine.last_feed_work();
            assert!(used >= 1 && used <= rest.len(), "{name}: used {used}");
            assert!(work <= bound, "{name}: {work} units in one call, bound {bound}");
            rest = &rest[used..];
            calls += 1;
            total += work;
            rig.events.clear();
        }
        assert!(
            total >= stream.len() + grid_operations * grid,
            "{name}: {total} units charged for {grid_operations} grid-wide operations"
        );
        // A grid unit is more than three budgets here, so no two sequences share a call.
        assert!(calls >= grid_operations / 7, "{name}: {calls} calls");
    }
}

#[test]
fn closed_blocks_can_be_evicted_with_their_history() {
    let mut rig = Rig::new(40, 6);
    for n in 0..3 {
        rig.feed([v("P"), "$ ".into(), v("X;cmd"), format!("out {n}\r\n"), v("E;0")].concat());
    }
    let memory = rig.engine.memory();
    assert_eq!(memory.blocks, 9);
    assert!(memory.store_bytes > 0);
    let revision = rig.engine.revision();

    let evicted = rig.engine.evict(id(2)).expect("a closed command");
    assert_eq!(evicted.len(), 2, "the command and its output");
    assert!(rig.engine.store(id(3)).is_none());
    assert_eq!(rig.engine.rows(id(3), 40, 0, 10), None);
    assert!(rig.engine.memory().store_bytes < memory.store_bytes);
    // Per block, in document order, for the retention policy.
    let per_block: Vec<BlockId> =
        rig.engine.memory().block_store_bytes.iter().map(|(block, _)| *block).collect();
    assert_eq!(per_block, [id(1), id(4), id(6), id(7), id(9)]);
    assert!(rig.engine.revision() > revision);
    assert_eq!(rig.texts(id(6)), ["out 1"]);
    // An open block cannot go.
    rig.feed([v("P"), "$ ".into()].concat());
    assert!(rig.engine.evict(id(10)).is_err());
}

/// Feeds `text` to a bare VT screen, driven the way its contract asks, with its rows put
/// into a store; returns the time taken.
fn bare_screen_time(text: &[u8]) -> Duration {
    let mut screen = AlacrittyScreen::new(120, 40, ScreenOptions::default()).expect("a screen");
    let mut store = SimpleRowStore::new();
    let start = Instant::now();
    for piece in text.chunks(64 * 1024) {
        let mut rest = piece;
        while !rest.is_empty() {
            let used = screen.feed(rest);
            rest = &rest[used..];
            store.append(120, screen.take_scrolled_rows().rows);
            let _ = screen.take_replies();
        }
    }
    let elapsed = start.elapsed();
    assert!(store.as_slice().len() > 100, "the text scrolled");
    elapsed
}

/// Feeds `text` through the whole engine as the output of one command; returns the time.
fn engine_time(text: &[u8]) -> Duration {
    let mut rig = Rig::new(120, 40);
    rig.feed([v("P"), "$ ".into(), v("X;cat big.txt")].concat());
    let start = Instant::now();
    for piece in text.chunks(64 * 1024) {
        rig.feed(piece);
        rig.events.clear();
    }
    let elapsed = start.elapsed();
    rig.feed(v("E;0"));
    assert!(rig.stored(id(3)).len() > 100, "the text scrolled");
    elapsed
}

/// Indicative only: dev profile, shared machine. Run with `--no-capture` to see the figures.
/// Each workload is measured three times, alternating, and the best time of each side counts.
#[test]
fn throughput_is_measured_on_plain_and_on_sgr_dense_text() {
    let megabyte = 1024 * 1024;
    let plain = "The quick brown fox jumps over the lazy dog 0123456789 abcdefghij\r\n";
    // Like `ls --color`: an SGR pair around every eight characters.
    let listing: String =
        (0..12).map(|n| format!("\x1b[01;34mdir{n:05}\x1b[0m ")).collect::<String>() + "\r\n";
    // A truecolor gradient: every cell sets its own background.
    let gradient: String = (0..100)
        .map(|n| format!("\x1b[48;2;{};{};{}m ", n * 2, 255 - n * 2, n))
        .collect::<String>()
        + "\x1b[0m\r\n";
    let workloads = [
        ("plain text", plain),
        ("SGR pair every 8 bytes", listing.as_str()),
        ("truecolor gradient", gradient.as_str()),
    ];
    for (name, line) in workloads {
        let text = line.repeat(megabyte / 2 / line.len());
        let bytes = text.as_bytes();
        let (mut screen, mut engine) = (Duration::MAX, Duration::MAX);
        for _ in 0..3 {
            screen = screen.min(bare_screen_time(bytes));
            engine = engine.min(engine_time(bytes));
        }
        let rate = |time: Duration| 1.0 / time.as_secs_f64().max(1e-9);
        println!(
            "throughput, 0.5 MiB of {name}: VT screen alone {:.1} MiB/s, whole engine {:.1} MiB/s, \
             engine time / screen time = {:.2}",
            rate(screen) / 2.0,
            rate(engine) / 2.0,
            engine.as_secs_f64() / screen.as_secs_f64().max(1e-9),
        );
    }
}

// ---- 15. properties ----------------------------------------------------------------------

fn bytes_of(text: &str) -> BoxedStrategy<Vec<u8>> {
    Just(text.as_bytes().to_vec()).boxed()
}

fn one_of(texts: &'static [&'static str]) -> BoxedStrategy<Vec<u8>> {
    proptest::sample::select(texts).prop_map(|text| text.as_bytes().to_vec()).boxed()
}

/// Shell markers of both channels, well-formed and not.
fn marker_fragment() -> BoxedStrategy<Vec<u8>> {
    let kinds = vec!["A", "B", "C", "D", "D;0", "D;2", "N", "L"];
    let open = (proptest::sample::select(kinds), 0..3u8).prop_map(|(kind, aid)| match aid {
        0 => o(kind).into_bytes(),
        aid => o(&format!("{kind};aid={aid}")).into_bytes(),
    });
    // `!` makes the fake verifier give up on the session (ADR-008 Amendment B).
    let verbs =
        vec!["P", "I", "X;make", "X", "E;0", "E", "W;/w", "H;sh;1", "Q", "P", "X", "E;1", "!"];
    let verified = (proptest::sample::select(verbs), 0..3u8).prop_map(|(verb, aid)| match aid {
        0 => v(verb).into_bytes(),
        aid => format!("\x1b]7711;{NONCE}@{aid};{verb}\x07").into_bytes(),
    });
    prop_oneof![
        4 => open,
        4 => verified,
        1 => bytes_of("\x1b]7711;bad;P\x07"),
        // A command that starts right after its prompt marker, with nothing in between.
        1 => Just([o("A"), o("C")].concat().into_bytes()),
        1 => Just([v("P"), v("X;ls")].concat().into_bytes()),
        1 => bytes_of("\x1b]7;file://h/tmp/x\x07"),
        1 => bytes_of("\x1b]9;9;C:\\x\x1b\\"),
        1 => bytes_of("\x1b]9;hello\x07"),
        1 => bytes_of("\x1b_Ga=q\x1b\\"),
    ]
    .boxed()
}

/// Text that only moves forward: no cursor addressing, no erasing.
fn text_fragment() -> BoxedStrategy<Vec<u8>> {
    prop_oneof![
        6 => "[a-zA-Z0-9 .,:/$#-]{1,24}".prop_map(String::into_bytes),
        3 => bytes_of("\r\n"),
        1 => one_of(&["h\u{e9}llo", "\u{4e2d}\u{6587}", "\u{1f600}", "na\u{ef}ve caf\u{e9}"]),
    ]
    .boxed()
}

/// Sequences that change modes or the pen and nothing else.
fn silent_fragment() -> BoxedStrategy<Vec<u8>> {
    one_of(&[
        "\x1b[?2004h",
        "\x1b[?2004l",
        "\x1b[?1000h",
        "\x1b[?1006h",
        "\x1b[?25l",
        "\x1b[?25h",
        "\x1b[1;31m",
        "\x1b[44m",
        "\x1b[m",
        "\x1b[>1u",
        "\x1b[<u",
        "\x1b=",
        "\x1b]0;title\x07",
        "\x1b]2;other\x1b\\",
        "\x07",
        "\x1b[6n",
        "\x1b[c",
    ])
}

/// Cursor movement, erasing, scrolling, the alt screen, resets, synchronized updates.
fn control_fragment() -> BoxedStrategy<Vec<u8>> {
    one_of(&[
        "\x1b[H",
        "\x1b[2J",
        "\x1b[3J",
        "\x1b[J",
        "\x1b[K",
        "\x1b[2K",
        "\x1b[A",
        "\x1b[5A",
        "\x1b[3B",
        "\x1b[4;7H",
        "\r",
        "\n",
        "\x08",
        "\t",
        "\x1b[3S",
        "\x1b[2T",
        "\x1b[2;4r",
        "\x1b[r",
        "\x1b[?6h",
        "\x1b[4b",
        "\x1b[2L",
        "\x1b[M",
        "\x1bM",
        "\x1b7",
        "\x1b8",
        "\x1b#8",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[?47h",
        "\x1b[?47l",
        "\x1b[?1047h",
        "\x1b[?1047l",
        "\x1b[?25;1049h",
        "\x1bc",
        "\x1b[?2026h",
        "\x1b[?2026l",
        "\x1b[22t",
        "\x1b[23t",
        "\x1b[?3h",
    ])
}

/// Broken input: cut-off sequences, cancelled ones, invalid UTF-8, raw bytes.
fn broken_fragment() -> BoxedStrategy<Vec<u8>> {
    prop_oneof![
        3 => one_of(&[
            "\x1b",
            "\x1b[",
            "\x1b[?10",
            "\x1b]",
            "\x1b]133;",
            "\x1b]133;A",
            "\x1b]7711;",
            "\x1b]0;unfinished",
            "\x1bP1$r",
            "\x1b_G",
            "\x18",
            "\x1a",
            "\x1b\\",
            "\x1b[?1049",
            "\x1b[2",
            "\x1b[38;2;1;2",
        ]),
        2 => proptest::collection::vec(any::<u8>(), 1..6),
        1 => proptest::sample::select(vec![
            b"\xc3".to_vec(),
            b"\xe4\xb8".to_vec(),
            b"\xf0\x9f\x98".to_vec(),
            b"\xff".to_vec(),
            b"\x80".to_vec(),
            b"\xc0\xaf".to_vec(),
        ]),
    ]
    .boxed()
}

fn any_stream(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![
            4 => text_fragment(),
            3 => marker_fragment(),
            2 => silent_fragment(),
            3 => control_fragment(),
            2 => broken_fragment(),
        ],
        0..max,
    )
    .prop_map(|parts| parts.concat())
}

fn cuts() -> impl Strategy<Value = Vec<usize>> {
    proptest::collection::vec(any::<usize>(), 0..8)
}

/// Sequences meant to exhaust memory or time.
fn hostile_fragment() -> BoxedStrategy<Vec<u8>> {
    prop_oneof![
        2 => one_of(&[
            "\x1b[9999S",
            "\x1b[9999T",
            "\x1b[9999L",
            "\x1b[9999b",
            "\x1b[9999;9999H",
            "\x1b[9999@",
            "\x1b[>31u",
            "\x1b[22t",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1bc",
            "\x1b[2J",
            "\x1b[3J",
            "\x1b[?2026h",
            "x\u{301}\u{301}\u{301}\u{301}",
            "\u{4e2d}",
        ]),
        2 => marker_fragment(),
        1 => (0usize..6_000).prop_map(|len| {
            let mut osc = b"\x1b]0;".to_vec();
            osc.resize(len + 4, b't');
            osc
        }),
        1 => (0usize..6_000).prop_map(|len| {
            let mut osc = b"\x1b]133;A;".to_vec();
            osc.resize(len + 8, b'p');
            osc.push(7);
            osc
        }),
        1 => (1usize..400).prop_map(|count| b"\x1b[1;".repeat(count)),
        1 => (1usize..300).prop_map(|count| [o("A"), "x".into(), o("C")].concat().into_bytes().repeat(count)),
        1 => (1usize..300).prop_map(|count| b"x\x1b[2J".repeat(count)),
        1 => (1usize..300).prop_map(|count| b"x\x1bc".repeat(count)),
        1 => (1usize..300).prop_map(|count| b"\x1b[?1049hx\x1b[?1049ly".repeat(count)),
        1 => (1usize..300).prop_map(|count| b"\x1b[9999S".repeat(count)),
        1 => (1usize..600).prop_map(|count| b"\x1b[S".repeat(count)),
        1 => (1usize..200).prop_map(|count| {
            [v("P"), "x".into(), v("X;c"), "y".into(), v("E")].concat().into_bytes().repeat(count)
        }),
        2 => proptest::collection::vec(any::<u8>(), 1..200),
        1 => (1usize..2_000).prop_map(|count| vec![b'\n'; count]),
    ]
    .boxed()
}

/// A piece of a stream that only moves forward.
#[derive(Debug, Clone)]
enum Part {
    Text(Vec<u8>),
    Silent(Vec<u8>),
    /// Prompt start, input start, output start, command end with and without a code.
    Marker(usize),
}

/// The characters of `text` that leave a mark: everything printable but blanks.
fn visible(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3000, ..ProptestConfig::default() })]

    /// (a) The result does not depend on how the stream is cut into `feed` calls
    /// (spec §5.3): same document, same rows, same events (but for the coalesced hints).
    #[test]
    fn results_do_not_depend_on_how_the_stream_is_cut(stream in any_stream(40), cuts in cuts()) {
        let mut whole = Rig::new(20, 6);
        whole.feed(&stream);
        let mut cut = Rig::new(20, 6);
        cut.feed_cut(&stream, &cuts);
        prop_assert_eq!(desyncs(&whole.events), []);
        prop_assert_eq!(cut.snapshot(), whole.snapshot());
        // A deadline, too, is a function of the stream.
        prop_assert_eq!(cut.engine.next_deadline(), whole.engine.next_deadline());

        whole.end();
        cut.end();
        prop_assert_eq!(desyncs(&cut.events), []);
        let ended = whole.snapshot();
        prop_assert_eq!(cut.snapshot(), ended.clone());
        prop_assert!(ended.blocks.iter().all(|block| block.lifecycle.is_closed()));
        prop_assert!(ended.alt_rows.is_none());
    }

    /// (b) Without cursor addressing and erasing, every printable character of the input is
    /// in the rows of some block, in stream order, exactly once.
    #[test]
    fn no_printable_character_is_lost(
        parts in proptest::collection::vec(
            prop_oneof![
                5 => text_fragment().prop_map(Part::Text),
                3 => (0..5usize).prop_map(Part::Marker),
                2 => silent_fragment().prop_map(Part::Silent),
            ],
            0..60,
        ),
        // One shell on one channel, so that blocks open in stream order.
        verified in any::<bool>(),
        cuts in cuts(),
        cols in 4u16..40,
    ) {
        let mut stream = Vec::new();
        let mut printed = Vec::new();
        for part in &parts {
            match part {
                Part::Text(bytes) => {
                    stream.extend_from_slice(bytes);
                    printed.extend_from_slice(bytes);
                }
                Part::Silent(bytes) => stream.extend_from_slice(bytes),
                Part::Marker(index) if verified => {
                    stream.extend(v(["P", "I", "X;x", "E;0", "E"][*index]).into_bytes());
                }
                Part::Marker(index) => {
                    stream.extend(o(["A", "B", "C", "D;0", "D"][*index]).into_bytes());
                }
            }
        }
        let mut rig = Rig::new(cols, 5);
        rig.feed_cut(&stream, &cuts);
        rig.end();
        let ids: Vec<BlockId> =
            rig.engine.document().blocks().map(|entry| entry.envelope.id).collect();
        let shown: String = ids.into_iter().flat_map(|block| rig.texts(block)).collect();
        prop_assert_eq!(visible(&shown), visible(&String::from_utf8_lossy(&printed)));
        prop_assert_eq!(desyncs(&rig.events), []);
    }

}

proptest! {
    // Heavier cases: each stream can scroll hundreds of thousands of rows.
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// (c) Hostile streams do not panic; the engine's own memory does not grow with them;
    /// document and stores stay within what the input can produce; and every call stays
    /// within its work bound (spec §5.6, §6.4).
    #[test]
    fn hostile_streams_stay_within_bounds(
        parts in proptest::collection::vec(hostile_fragment(), 0..24),
        step in prop_oneof![Just(64 * 1024usize), 1usize..3_000],
        size in prop_oneof![Just((20u16, 6u16)), Just((2, 1)), Just((80, 24)), Just((300, 3))],
    ) {
        let stream: Vec<u8> = parts.concat();
        let (cols, rows) = (usize::from(size.0), usize::from(size.1));
        let config = EngineConfig { max_bytes_per_step: step, ..config(size.0, size.1) };
        let mut rig = Rig::with_config(config);
        // The engine's own buffers: scanner (payload limit + 16), OSC prefix and titles,
        // the parked grid, replies, the action scratch buffer. Nothing scales with the input.
        let transient = 8_192 + 16 + 2 * 4_096 + 18 * 8_192 + cols * rows * 256 + 4_096 + 64 * 1024;
        let work_bound = step.max(1) + overshoot(size.0, size.1);
        let mut rest: &[u8] = &stream;
        while !rest.is_empty() {
            let used = rig.engine.feed(rest, T0, &mut rig.events, &mut rig.replies);
            prop_assert!(used >= 1 && used <= step.max(1) && used <= rest.len(), "used {}", used);
            let work = rig.engine.last_feed_work();
            prop_assert!(work <= work_bound, "{} units, bound {}", work, work_bound);
            rest = &rest[used..];
            let memory = rig.engine.memory();
            prop_assert!(memory.transient_bytes <= transient, "{}", memory.transient_bytes);
            rig.events.clear();
            rig.replies.clear();
        }
        rig.engine.document().validate().expect("a valid document");

        // The document: a block needs at least three bytes of input (`x`, then `ESC c`), and
        // holds its entry, its index slot, and at most a command line and a working
        // directory within the payload limit (their buffers may be twice that).
        let memory = rig.engine.memory();
        prop_assert!(memory.blocks <= stream.len() / 3 + 1);
        let per_block =
            std::mem::size_of::<BlockEntry>() + 48 + 4 * SegLimits::DEFAULT_MAX_PAYLOAD_BYTES;
        prop_assert!(memory.document_bytes >= memory.blocks * std::mem::size_of::<BlockEntry>());
        prop_assert!(memory.document_bytes <= memory.blocks * per_block);

        // The stores: one input byte puts at most a screen of rows into history (a scroll
        // sequence) or the rows a REP of double-width characters fills; a row holds at most
        // `cols` cells of one character with up to 32 marks and one style run each.
        let ids: Vec<BlockId> =
            rig.engine.document().blocks().map(|entry| entry.envelope.id).collect();
        let stored: usize = ids
            .iter()
            .map(|block| rig.engine.store(*block).map_or(0, |store| store.as_slice().len()))
            .sum();
        let row_bound = stream.len() * (rows + 16_384 / cols + 2) + rows;
        prop_assert!(stored <= row_bound, "{} rows stored, bound {}", stored, row_bound);
        prop_assert!(memory.store_bytes <= stored * (cols * 312 + 64));
        let listed: usize = memory.block_store_bytes.iter().map(|(_, bytes)| bytes).sum();
        prop_assert_eq!(listed, memory.store_bytes);

        rig.engine.resize(7, 3, T0, &mut rig.events);
        rig.engine.tick(Timestamp(u64::MAX), &mut rig.events);
        rig.end();
        prop_assert!(rig.engine.memory().transient_bytes <= transient);
        prop_assert!(rig.engine.document().blocks().all(|e| e.envelope.lifecycle.is_closed()));
    }

}

/// The client of the hint-coverage property: it holds the rows of every block at the PTY
/// width and re-reads only what `RowsChanged` names. After a resize it lays out closed
/// blocks anew, as the module documentation says a client must.
fn follow_hints(
    engine: &mut SessionEngine<AlacrittyScreen, BlockHistory>,
    held: &mut HashMap<BlockId, Vec<Row>>,
    events: &mut Vec<EngineEvent>,
    resized: bool,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(desyncs(events), []);
    let cols = engine.size().0;
    let blocks: Vec<(BlockId, bool)> = engine
        .document()
        .blocks()
        .map(|entry| (entry.envelope.id, entry.envelope.lifecycle.is_closed()))
        .collect();
    if resized {
        for (block, closed) in &blocks {
            if *closed {
                held.insert(*block, engine.rows(*block, cols, 0, u32::MAX).expect("the block"));
            }
        }
    }
    for event in events.drain(..) {
        if let EventKind::RowsChanged { block, first_row, .. } = event.kind {
            let rows = held.entry(block).or_default();
            prop_assert!(
                first_row <= rows.len() as u64,
                "a hint from row {} for a client that holds {} rows",
                first_row,
                rows.len()
            );
            rows.truncate(first_row as usize);
            rows.extend(engine.rows(block, cols, first_row, u32::MAX).expect("the block"));
        }
    }
    // During a synchronized update the hints are held back, and so is the comparison.
    if !engine.modes().synchronized_update {
        for (block, _) in blocks {
            let all = engine.rows(block, cols, 0, u32::MAX).expect("the block");
            let have = held.get(&block).cloned().unwrap_or_default();
            prop_assert_eq!(have, all, "block {} at {} columns", block, cols);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3000, ..ProptestConfig::default() })]

    /// Hint coverage: a client that re-reads exactly the rows `RowsChanged` names, on the
    /// reflowing history and across resizes, always holds what a full read returns. This is
    /// what makes it safe to leave the hints out of property (a).
    #[test]
    fn a_client_that_follows_the_row_hints_holds_every_row(
        stream in any_stream(40),
        cuts in cuts(),
        resizes in proptest::collection::vec((any::<usize>(), 2u16..30, 1u16..8), 0..4),
    ) {
        let mut engine = engine_on::<BlockHistory>(20, 6);
        let mut held = HashMap::new();
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (stream.len() + 1)).collect();
        cuts.push(stream.len());
        cuts.sort_unstable();
        let steps = cuts.len();
        let mut start = 0;
        for (step, cut) in cuts.into_iter().enumerate() {
            let mut rest = &stream[start..cut];
            start = cut;
            while !rest.is_empty() {
                let used = engine.feed(rest, T0, &mut events, &mut replies);
                rest = &rest[used..];
            }
            follow_hints(&mut engine, &mut held, &mut events, false)?;
            for (at, cols, rows) in &resizes {
                if at % steps == step {
                    engine.resize(*cols, *rows, T0, &mut events);
                    follow_hints(&mut engine, &mut held, &mut events, true)?;
                }
            }
        }
        engine.tick(Timestamp(u64::MAX), &mut events);
        follow_hints(&mut engine, &mut held, &mut events, false)?;
        engine.session_ended(T0, &mut events);
        follow_hints(&mut engine, &mut held, &mut events, false)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3000, ..ProptestConfig::default() })]

    /// (d) Every event names a block that is in the document, revisions only grow, row
    /// hints match what can be read, and a closed block never changes again (spec §5.3):
    /// not its content, not its lifecycle, not its metadata. Its trust labels can be
    /// withdrawn, once, by `VerificationLost` and by nothing else (ADR-021, amendment);
    /// from then on nothing is labelled verified.
    #[test]
    fn events_match_the_document_and_closed_blocks_never_change(
        stream in any_stream(40),
        cuts in cuts(),
        resize_at in any::<usize>(),
    ) {
        let mut rig = Rig::new(20, 6);
        let mut closed_blocks: Vec<(BlockId, BlockEntry, Vec<Row>)> = Vec::new();
        let mut revision = 0;
        // Verification ended; and it ended for a reason that withdrew the labels.
        let (mut ended, mut lost) = (false, false);
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (stream.len() + 1)).collect();
        cuts.push(stream.len());
        cuts.sort_unstable();
        let mut start = 0;
        for (step, cut) in cuts.iter().copied().chain([usize::MAX]).enumerate() {
            match cut {
                usize::MAX => rig.end(),
                cut => {
                    rig.feed(&stream[start..cut]);
                    start = cut;
                }
            }
            if step == resize_at % 9 {
                rig.engine.resize(13, 4, T0, &mut rig.events);
            }
            let events = std::mem::take(&mut rig.events);
            for (index, event) in events.iter().enumerate() {
                let diagnostic = matches!(event.kind, EventKind::Diagnostic(_));
                prop_assert_eq!(event.revision, revision + u64::from(!diagnostic));
                revision = event.revision;
                let block = match &event.kind {
                    EventKind::BlockOpened { id, .. }
                    | EventKind::BlockMetaChanged { id }
                    | EventKind::BlockClosed { id, .. }
                    | EventKind::ScrollBlockToTop { id } => Some(*id),
                    EventKind::RowsChanged { block, .. } => Some(*block),
                    _ => None,
                };
                if let Some(block) = block {
                    prop_assert!(rig.engine.document().get(block).is_some(), "{:?}", event);
                }
                match &event.kind {
                    EventKind::VerificationLost { reason } => {
                        prop_assert!(!ended, "verification is lost once");
                        ended = true;
                        // Only the hello reasons withdraw what was labelled before.
                        if reason.withdraws_labels() {
                            lost = true;
                            for (_, entry, _) in &mut closed_blocks {
                                *entry = unverified(entry);
                            }
                        }
                    }
                    EventKind::BlockOpened { id, kind, parent, trust } => {
                        prop_assert!(!ended || *trust == Trust::Unverified, "{:?}", event);
                        // The document is read after the call: a label reported here may
                        // have been withdrawn later in the same call.
                        let lost_since = events[index..].iter().any(|later| {
                            matches!(later.kind, EventKind::VerificationLost { reason }
                                if reason.withdraws_labels())
                        });
                        let label = if lost_since { Trust::Unverified } else { *trust };
                        let envelope = &rig.entry(*id).envelope;
                        prop_assert_eq!(
                            (envelope.kind, envelope.parent, envelope.trust),
                            (*kind, *parent, label)
                        );
                        prop_assert!(!closed_blocks.iter().any(|(closed, ..)| closed == id));
                    }
                    EventKind::BlockClosed { id, lifecycle } => {
                        prop_assert_eq!(rig.entry(*id).envelope.lifecycle, *lifecycle);
                        let rows = rig.all_rows(*id);
                        closed_blocks.push((*id, rig.entry(*id).clone(), rows));
                    }
                    // The last hint of a call describes the block as it can be read now.
                    EventKind::RowsChanged { block, first_row, row_count }
                        if index + 1 == events.len() =>
                    {
                        let cols = rig.engine.size().0;
                        prop_assert_eq!(
                            rig.engine.row_count(*block, cols),
                            Some(first_row + row_count)
                        );
                    }
                    EventKind::Diagnostic(EngineDiagnostic::Desync(what)) => {
                        prop_assert!(false, "desync {:?}", what);
                    }
                    _ => {}
                }
            }
            prop_assert_eq!(rig.engine.revision(), revision);
            if lost {
                prop_assert!(!rig.engine.document().blocks().any(any_verified));
                prop_assert_ne!(rig.engine.cwd().map(|cwd| cwd.trust), Some(Trust::Verified));
            }
            for (block, entry, rows) in &closed_blocks {
                prop_assert_eq!(rig.entry(*block), entry, "a closed block's entry changed");
                prop_assert_eq!(&rig.all_rows(*block), rows, "a closed block's rows changed");
            }
        }
    }
}

// ---- F-62: a call without events changes nothing a client can read ----------------------

/// The case the F-62 property found: on the alt screen, a marker right after a cut-off UTF-8
/// character. The scanner's stand-in for the marker ends the character, the screen shows
/// U+FFFD, and the call must say so with an alt-screen row hint.
#[test]
fn a_marker_that_ends_a_cut_off_character_on_the_alt_screen_comes_with_a_hint() {
    for step in [1, 64 * 1024] {
        let mut rest: &[u8] = b"\xc3\x1b]9;9;C:\\x\x1b\\";
        let config = EngineConfig { max_bytes_per_step: step, ..config(20, 6) };
        let mut rig = Rig::with_config(config);
        rig.feed("\x1b[?1049h");
        rig.take();
        let mut hinted = false;
        while !rest.is_empty() {
            let before = rig.engine.alt_screen_rows();
            let used = rig.engine.feed(rest, T0, &mut rig.events, &mut rig.replies);
            rest = &rest[used..];
            let events = rig.take();
            if rig.engine.alt_screen_rows() != before {
                assert!(
                    events
                        .iter()
                        .any(|kind| matches!(kind, EventKind::AltScreenRowsChanged { .. })),
                    "step {step}: the alt screen changed without a hint: {events:?}"
                );
                hinted = true;
            }
        }
        assert!(hinted, "step {step}: the screen shows the replacement character");
        let rows = rig.engine.alt_screen_rows().expect("the alt screen");
        assert_eq!(rows[0].text, "\u{fffd}");
    }
}

/// What a client reads of an engine (STATUS F-62): the document, every block's rows and row
/// count at the PTY width, the cursor, the alt screen's rows; and the alt screen's cursor, for
/// the second half of the rule.
#[derive(Debug, Clone, PartialEq)]
struct Views {
    blocks: Vec<BlockEntry>,
    alt_screen: Option<AltScreen>,
    alt_screen_bytes: u64,
    rows: Vec<(Option<u64>, Option<Vec<Row>>)>,
    cursor: Option<(BlockId, u64, CursorState)>,
    alt_rows: Option<Vec<Row>>,
    alt_cursor: Option<CursorState>,
}

fn views(engine: &mut Engine) -> Views {
    let cols = engine.size().0;
    let blocks: Vec<BlockEntry> = engine.document().blocks().cloned().collect();
    let rows = blocks
        .iter()
        .map(|entry| {
            let id = entry.envelope.id;
            (engine.row_count(id, cols), engine.rows(id, cols, 0, u32::MAX))
        })
        .collect();
    Views {
        alt_screen: engine.document().alt_screen(),
        alt_screen_bytes: engine.document().alt_screen_bytes(),
        blocks,
        rows,
        cursor: engine.cursor(),
        alt_rows: engine.alt_screen_rows(),
        alt_cursor: engine.alt_screen_cursor(),
    }
}

/// What a resize to another size cannot change unannounced (STATUS F-62, F-65): a new width
/// changes how every open block is read, which the worker announces itself; every block's
/// entry, the alt-screen context, and the rows of every block that was closed before the call,
/// laid out at one fixed width, stay as they were (spec §5.3: closed blocks are final).
#[derive(Debug, Clone, PartialEq)]
struct Fixed {
    blocks: Vec<BlockEntry>,
    alt_screen: Option<AltScreen>,
    alt_screen_bytes: u64,
    closed: Vec<(BlockId, Option<u64>, Option<Vec<Row>>)>,
}

/// [`Fixed`] with the rows of the blocks in `closed` read `cols` wide.
fn fixed(engine: &mut Engine, cols: u16, closed: &[BlockId]) -> Fixed {
    Fixed {
        blocks: engine.document().blocks().cloned().collect(),
        alt_screen: engine.document().alt_screen(),
        alt_screen_bytes: engine.document().alt_screen_bytes(),
        closed: closed
            .iter()
            .map(|&id| (id, engine.row_count(id, cols), engine.rows(id, cols, 0, u32::MAX)))
            .collect(),
    }
}

/// The checks of a resize that changed the size (STATUS F-65): the closed blocks are the same
/// at the old width whatever the call appended; with no event at all, nothing of [`Fixed`]
/// changed; and on the alt screen, whose rows a client reads at the new size, the call says so
/// with `AltScreenRowsChanged`.
fn check_resize(
    engine: &mut Engine,
    before: &Fixed,
    old_cols: u16,
    sync_before: bool,
    events: &[EngineEvent],
) -> Result<(), TestCaseError> {
    let closed: Vec<BlockId> = before.closed.iter().map(|(id, ..)| *id).collect();
    let after = fixed(engine, old_cols, &closed);
    prop_assert_eq!(&after.closed, &before.closed, "a resize changed a closed block's rows");
    for entry in before.blocks.iter().filter(|entry| entry.envelope.lifecycle.is_closed()) {
        let now = after.blocks.iter().find(|now| now.envelope.id == entry.envelope.id);
        prop_assert_eq!(now, Some(entry), "a resize changed a closed block's entry");
    }
    if sync_before || engine.modes().synchronized_update {
        return Ok(());
    }
    if events.is_empty() {
        prop_assert_eq!(&after, before, "a resize appended no event but changed the document");
    }
    if engine.alt_screen_rows().is_some() {
        let hinted =
            events.iter().any(|event| matches!(event.kind, EventKind::AltScreenRowsChanged { .. }));
        prop_assert!(hinted, "a resize on the alt screen without an alt-screen hint: {:?}", events);
    }
    Ok(())
}

/// Position and visibility of a cursor: what "a cursor move or visibility change" is about.
fn place(cursor: &CursorState) -> (u16, u16, bool) {
    (cursor.row, cursor.col, cursor.visible)
}

/// One public call of the engine.
#[derive(Debug, Clone)]
enum Call {
    Feed(Vec<u8>),
    /// Time passes by this many milliseconds, then `tick`.
    Tick(u64),
    Resize(u16, u16),
}

/// Bytes that move the cursor, show or hide it, or change its shape, and nothing else.
fn cursor_fragment() -> BoxedStrategy<Vec<u8>> {
    one_of(&[
        "\x1b[C",
        "\x1b[2D",
        "\x1b[A",
        "\x1b[3;5H",
        "\x1b[H",
        "\r",
        "\x08",
        "\x1b7",
        "\x1b8",
        "\x1b[s",
        "\x1b[u",
        "\x1b[?25l",
        "\x1b[?25h",
        "\x1b[5 q",
        "\x1b[2 q",
        "\x1b[0 q",
        "\x1b[?12h",
        "\x1b[?12l",
        "\x1b[?2026h",
        "\x1b[?2026l",
    ])
}

fn engine_calls() -> impl Strategy<Value = Vec<Call>> {
    proptest::collection::vec(
        prop_oneof![
            8 => any_stream(6).prop_map(Call::Feed),
            4 => proptest::collection::vec(cursor_fragment(), 1..4)
                .prop_map(|parts| Call::Feed(parts.concat())),
            2 => (0u64..2_000).prop_map(Call::Tick),
            1 => (2u16..30, 1u16..8).prop_map(|(cols, rows)| Call::Resize(cols, rows)),
        ],
        0..40,
    )
}

/// Checks STATUS F-62 for one call: `before` and `sync_before` were read before it, `events`
/// is what it appended.
fn check_call(
    engine: &mut Engine,
    before: &Views,
    sync_before: bool,
    events: &[EngineEvent],
    call: &str,
    compare: bool,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(desyncs(events), []);
    let after = views(engine);
    let inside_sync = sync_before || engine.modes().synchronized_update;
    if inside_sync {
        return Ok(());
    }
    if events.is_empty() && compare {
        prop_assert_eq!(
            &after,
            before,
            "{} appended no event but changed what a client reads",
            call
        );
    }
    // A cursor move or visibility change comes with a row hint.
    if let (Some(old), Some(new)) = (&before.cursor, &after.cursor)
        && (old.0, old.1, place(&old.2)) != (new.0, new.1, place(&new.2))
    {
        let hinted = events.iter().any(
            |event| matches!(event.kind, EventKind::RowsChanged { block, .. } if block == new.0),
        );
        prop_assert!(
            hinted,
            "{}: the cursor moved {:?} -> {:?} without a row hint",
            call,
            old,
            new
        );
    }
    if let (Some(old), Some(new)) = (&before.alt_cursor, &after.alt_cursor)
        && place(old) != place(new)
    {
        let hinted =
            events.iter().any(|event| matches!(event.kind, EventKind::AltScreenRowsChanged { .. }));
        prop_assert!(
            hinted,
            "{}: the alt-screen cursor moved {:?} -> {:?} without a hint",
            call,
            old,
            new
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    /// STATUS F-62, the engine contract the publisher relies on ("# Events" in the `engine`
    /// documentation): a call that appends no event changed nothing a client can read, except
    /// inside a synchronized update, and a cursor move or visibility change comes with a row
    /// hint. Every `feed` call is checked on its own, as the session worker makes them.
    #[test]
    fn a_call_without_events_changes_nothing_a_client_can_read(
        calls in engine_calls(),
        step in prop_oneof![Just(64 * 1024usize), 1usize..64],
    ) {
        let config = EngineConfig {
            max_bytes_per_step: step,
            idle_timeout: Duration::from_millis(1_000),
            ..config(20, 6)
        };
        let mut rig = Rig::with_config(config);
        let mut now = T0;
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        for call in &calls {
            match call {
                Call::Feed(bytes) => {
                    let mut rest: &[u8] = bytes;
                    loop {
                        let before = views(&mut rig.engine);
                        let sync = rig.engine.modes().synchronized_update;
                        let used = rig.engine.feed(rest, now, &mut events, &mut replies);
                        check_call(&mut rig.engine, &before, sync, &events, "feed", true)?;
                        events.clear();
                        rest = &rest[used..];
                        if rest.is_empty() || used == 0 {
                            break;
                        }
                    }
                }
                Call::Tick(ms) => {
                    now = Timestamp(now.0 + ms);
                    let before = views(&mut rig.engine);
                    let sync = rig.engine.modes().synchronized_update;
                    rig.engine.tick(now, &mut events);
                    check_call(&mut rig.engine, &before, sync, &events, "tick", true)?;
                    events.clear();
                }
                Call::Resize(cols, rows) => {
                    let before = views(&mut rig.engine);
                    let sync = rig.engine.modes().synchronized_update;
                    let size = rig.engine.size();
                    let closed: Vec<BlockId> = before
                        .blocks
                        .iter()
                        .filter(|entry| entry.envelope.lifecycle.is_closed())
                        .map(|entry| entry.envelope.id)
                        .collect();
                    let fixed_before = fixed(&mut rig.engine, size.0, &closed);
                    rig.engine.resize(*cols, *rows, now, &mut events);
                    // A new width changes how every open block is read; the worker announces
                    // that to subscribers itself ("How the worker drives it"), so the whole
                    // view is compared only when the size stayed; otherwise what a new size
                    // cannot change is ([`check_resize`]).
                    let resized = rig.engine.size() != size;
                    check_call(&mut rig.engine, &before, sync, &events, "resize", !resized)?;
                    if resized {
                        check_resize(&mut rig.engine, &fixed_before, size.0, sync, &events)?;
                    }
                    events.clear();
                }
            }
        }
        let before = views(&mut rig.engine);
        let sync = rig.engine.modes().synchronized_update;
        rig.engine.session_ended(now, &mut events);
        check_call(&mut rig.engine, &before, sync, &events, "session_ended", true)?;
    }
}

/// ADR-021 §2 with the bytes of cmd's first prompt (banner, then `CMD_PROMPT`): the input start
/// closes the prompt and opens the command, and the shell waits for input with the cursor in
/// that command's output region, where cmd echoes what is typed. This is what a client sees as
/// "a prompt-level shell is ready" (WP M1-27 follow-up: `console-mux` live tests).
#[test]
fn a_prompt_level_shell_waits_for_input_in_its_open_command_s_region() {
    let mut rig = Rig::new(120, 30);
    let cwd = "C:\\Users\\x\\work";
    rig.feed(format!(
        "\x1b[?25l\x1b[2J\x1b[m\x1b[HMicrosoft Windows [Version 10.0.19045]\r\n\x1b[?25h\r\n\
         \x1b]133;D;aid=cmd\x1b\\\x1b]133;A;aid=cmd\x1b\\\x1b]9;9;{cwd}\x1b\\{cwd}>\
         \x1b]133;B;aid=cmd;level=prompt\x1b\\"
    ));
    assert_eq!(rig.kinds(), [GenericOutput, Prompt, Command, TerminalOutput]);
    let region = rig.entry(id(4)).envelope.clone();
    assert_eq!((region.parent, region.lifecycle), (Some(id(3)), BlockLifecycle::Active));
    assert_eq!(rig.entry(id(3)).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.entry(id(2)).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.engine.cursor().map(|(block, ..)| block), Some(id(4)));
    // The console host moves the cursor and the user types: still that region.
    rig.feed("\x1b[?25l\x1b[3;19H\x1b[?25hdir");
    assert_eq!(rig.engine.cursor().map(|(block, ..)| block), Some(id(4)));
    assert_eq!(rig.kinds(), [GenericOutput, Prompt, Command, TerminalOutput]);
}
