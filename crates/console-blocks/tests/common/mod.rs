//! Shared test rig: a segmenter wired to a document, checking the invariants that must hold
//! after every single input (spec §5.3 invariants, ADR-021 §1).

// Each test binary uses its own subset of these helpers.
#![allow(dead_code)]

use console_blocks::{
    BlockEntry, Document, MarkerKind, SegAction, SegDiagnostic, SegInput, SegLimits, SegPhase,
    Segmenter, ShellMarker,
};
use console_domain::{BlockId, BlockKind, DocumentId, ResourceId, Timestamp, Trust};

/// A deterministic block-id source (ADR-021 §6): the `n`-th id depends only on `seed` and
/// `n`. The bytes form a version-7 UUID, which is what `BlockId` requires.
pub fn sequential_ids(seed: u8) -> impl FnMut() -> BlockId + Send + 'static {
    let mut counter: u64 = 0;
    move || {
        counter += 1;
        let mut bytes = [0u8; 16];
        bytes[0] = seed;
        bytes[6] = 0x70;
        bytes[8] = 0x80;
        bytes[9..].copy_from_slice(&counter.to_be_bytes()[1..]);
        BlockId::from_bytes(&bytes).expect("a version-7 UUID")
    }
}

/// A segmenter and the document its actions build.
pub struct Rig {
    pub seg: Segmenter,
    pub doc: Document,
    clock: u64,
    /// Total output bytes fed so far.
    pub fed_bytes: u64,
    /// Every routing action so far, in order: the target block (`None` for the alt screen)
    /// and the length.
    pub routes: Vec<(Option<BlockId>, usize)>,
    /// Every action so far, in order.
    pub log: Vec<SegAction>,
}

impl Rig {
    pub fn new() -> Self {
        Self::with_limits(SegLimits::default())
    }

    pub fn with_limits(limits: SegLimits) -> Self {
        Self::replayable(limits, DocumentId::new(), ResourceId::new(), 1)
    }

    /// A rig whose every id is given: two of them fed the same inputs must end up equal.
    pub fn replayable(
        limits: SegLimits,
        document: DocumentId,
        session: ResourceId,
        seed: u8,
    ) -> Self {
        Self {
            seg: Segmenter::new(limits, sequential_ids(seed)),
            doc: Document::new(document, session),
            clock: 0,
            fed_bytes: 0,
            routes: Vec::new(),
            log: Vec::new(),
        }
    }

    /// Feeds one input, applies the actions, and checks the per-step invariants. Returns
    /// the actions.
    pub fn feed(&mut self, input: SegInput) -> Vec<SegAction> {
        let fed = match input {
            SegInput::Output { len, .. } => len,
            _ => 0,
        };
        let unverified_marker = matches!(&input, SegInput::Marker(marker) if !marker.verified);
        let mut actions = Vec::new();
        self.seg.handle(input, &mut actions);
        self.clock += 1;

        let mut routed = Vec::new();
        for action in &actions {
            // ADR-021 §1: a marker on the open channel may open, close, and label only
            // unverified blocks. A block labelled `Verified` belongs to a verified shell.
            if unverified_marker {
                let touched = match action {
                    SegAction::OpenBlock { trust, .. } => {
                        assert_eq!(*trust, Trust::Unverified, "{action:?}");
                        None
                    }
                    SegAction::CloseBlock { id, .. } => Some(*id),
                    SegAction::SetCommandMeta { block, trust, .. } => {
                        assert_eq!(*trust, Trust::Unverified, "{action:?}");
                        Some(*block)
                    }
                    SegAction::ClearActiveScreen { block, .. } => Some(*block),
                    _ => None,
                };
                if let Some(entry) = touched.and_then(|id| self.doc.get(id)) {
                    assert_eq!(
                        entry.envelope.trust,
                        Trust::Unverified,
                        "an unverified marker touched a verified block: {action:?}"
                    );
                }
            }
            if let Err(error) = self.doc.apply(action, Timestamp(self.clock)) {
                panic!("action {action:?} did not apply: {error} (all actions: {actions:?})");
            }
            match action {
                SegAction::RouteOutput { block, len } => {
                    // Blocks receive nothing while the alt screen is active (spec §5.7),
                    // and the target is the one region active for routing.
                    assert!(self.doc.alt_screen().is_none(), "a block got alt-screen output");
                    let innermost = self.doc.innermost_region().map(|entry| entry.envelope.id);
                    assert_eq!(innermost, Some(*block), "output routed past the innermost");
                    routed.push((Some(*block), *len));
                }
                SegAction::RouteAltScreen { len } => {
                    assert!(self.doc.alt_screen().is_some(), "alt-screen bytes without one");
                    routed.push((None, *len));
                }
                _ => {}
            }
        }
        if let Err(error) = self.doc.validate() {
            panic!("document invalid after {actions:?}: {error:?}");
        }

        // Every output byte is routed exactly once, by one action, in the same step.
        if fed == 0 {
            assert!(routed.is_empty(), "bytes routed without output: {actions:?}");
        } else {
            assert_eq!(routed.len(), 1, "one output must be routed by one action: {actions:?}");
            assert_eq!(routed[0].1, fed, "routed length differs from the output: {actions:?}");
        }
        self.fed_bytes += fed as u64;
        self.routes.extend(routed);
        self.log.extend(actions.iter().cloned());

        let state = self.seg.state();
        assert_eq!(state.alt_screen, self.doc.alt_screen().is_some());
        assert_eq!(state.depth == 0, state.phase == SegPhase::NotIntegrated);
        // One open region per shell context at most (plus none while not integrated).
        assert!(self.doc.open_region_count() <= state.depth.max(1));
        actions
    }

    /// Drawing output that leaves the cursor at column 0.
    pub fn output(&mut self, len: usize) -> Vec<SegAction> {
        self.feed(SegInput::Output { len, cursor_at_line_start: true, draws: true })
    }

    /// Drawing output that leaves the cursor in the middle of a line.
    pub fn output_mid_line(&mut self, len: usize) -> Vec<SegAction> {
        self.feed(SegInput::Output { len, cursor_at_line_start: false, draws: true })
    }

    /// Bytes that draw nothing: cursor movement, mode changes, erase sequences.
    pub fn control_output(&mut self, len: usize) -> Vec<SegAction> {
        self.feed(SegInput::Output { len, cursor_at_line_start: true, draws: false })
    }

    /// A verified marker without `aid`.
    pub fn marker(&mut self, kind: MarkerKind) -> Vec<SegAction> {
        self.feed(SegInput::Marker(ShellMarker::new(kind, true)))
    }

    /// An unverified marker without `aid`.
    pub fn unverified(&mut self, kind: MarkerKind) -> Vec<SegAction> {
        self.feed(SegInput::Marker(ShellMarker::new(kind, false)))
    }

    /// A marker with an `aid`.
    pub fn marker_from(&mut self, aid: &str, verified: bool, kind: MarkerKind) -> Vec<SegAction> {
        self.feed(SegInput::Marker(ShellMarker::new(kind, verified).with_aid(aid)))
    }

    pub fn phase(&self) -> SegPhase {
        self.seg.state().phase
    }

    pub fn blocks(&self) -> Vec<BlockEntry> {
        self.doc.blocks().cloned().collect()
    }

    pub fn kinds(&self) -> Vec<BlockKind> {
        self.doc.blocks().map(|entry| entry.envelope.kind).collect()
    }

    pub fn of_kind(&self, kind: BlockKind) -> Vec<BlockEntry> {
        self.doc.blocks().filter(|entry| entry.envelope.kind == kind).cloned().collect()
    }

    pub fn block(&self, id: BlockId) -> BlockEntry {
        self.doc.get(id).cloned().expect("block exists")
    }

    /// Bytes held by blocks plus bytes sent to the alt screen.
    pub fn routed_bytes(&self) -> u64 {
        self.doc.blocks().map(|entry| entry.output_bytes).sum::<u64>() + self.doc.alt_screen_bytes()
    }

    /// Number of ancestors of a block.
    pub fn depth_of(&self, id: BlockId) -> usize {
        let mut depth = 0;
        let mut current = self.block(id).envelope.parent;
        while let Some(parent) = current {
            depth += 1;
            current = self.block(parent).envelope.parent;
        }
        depth
    }
}

/// The diagnostics among `actions`.
pub fn diagnostics(actions: &[SegAction]) -> Vec<SegDiagnostic> {
    actions
        .iter()
        .filter_map(|action| match action {
            SegAction::Diagnostic(diagnostic) => Some(*diagnostic),
            _ => None,
        })
        .collect()
}

/// The ids of the blocks `actions` open, in order.
pub fn opened(actions: &[SegAction]) -> Vec<BlockId> {
    actions
        .iter()
        .filter_map(|action| match action {
            SegAction::OpenBlock { id, .. } => Some(*id),
            _ => None,
        })
        .collect()
}

/// The block that `actions` route output to.
pub fn routed_to(actions: &[SegAction]) -> BlockId {
    actions
        .iter()
        .find_map(|action| match action {
            SegAction::RouteOutput { block, .. } => Some(*block),
            _ => None,
        })
        .expect("the actions route output to a block")
}

pub const A: MarkerKind = MarkerKind::PromptStart;
pub const B: MarkerKind = MarkerKind::InputStart { prompt_level: false };
/// `B` from a prompt-level shell such as cmd.exe (ADR-021 §2).
pub const B_PROMPT_LEVEL: MarkerKind = MarkerKind::InputStart { prompt_level: true };
pub const C: MarkerKind = MarkerKind::OutputStart;

/// `D` with an exit code.
pub fn d(exit: i32) -> MarkerKind {
    MarkerKind::CommandEnd { exit: Some(exit) }
}

/// `D` without an exit code.
pub const D_BARE: MarkerKind = MarkerKind::CommandEnd { exit: None };

pub fn command_line(text: &str) -> MarkerKind {
    MarkerKind::CommandLine { text: text.to_owned(), truncated: false }
}

pub fn cwd(path: &str) -> MarkerKind {
    MarkerKind::Cwd(path.to_owned())
}
