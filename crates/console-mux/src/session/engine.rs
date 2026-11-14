//! What code outside the session worker may do with a session's engine (spec §5.3, §5.6).

use std::cell::RefCell;
use std::rc::Rc;

use console_blocks::engine::{EngineMemory, MarkerVerifier, RejectAll, Verification};
use console_blocks::{
    BlockEntry, BlockHistory, Document, DocumentError, Labeled, RowStore, SegState, SessionEngine,
};
use console_domain::BlockId;
use console_terminal::{CursorState, DefaultScreen, Modes, Row, VtScreen};

/// The engine of a session: the default VT backend with the compact per-block history
/// (ADR-011, spec §5.6).
pub(crate) type Engine = SessionEngine<DefaultScreen, BlockHistory>;

/// Access to a session's engine from the session's worker thread: everything a reader needs,
/// and eviction (spec §5.3, §5.6).
///
/// The methods are those of [`SessionEngine`] with the same meaning. What is **not** here is
/// what only the worker may call, because each has a duty attached that the worker carries
/// (ADR-022 "Duties of the session worker"): `feed`, `resize`, `tick`, and `session_ended`.
pub trait EngineAccess {
    /// The session's block document.
    fn document(&self) -> &Document;
    /// The revision of the last engine event.
    fn revision(&self) -> u64;
    /// Rows `[first, first + max)` of a block, laid out `cols` wide where the block is history.
    fn rows(&mut self, block: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>>;
    /// Number of rows [`rows`](Self::rows) can return for `block` at `cols`.
    fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64>;
    /// The cursor of the region that owns the screen.
    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)>;
    /// The rows of the alt screen while it is active (spec §5.7).
    fn alt_screen_rows(&self) -> Option<Vec<Row>>;
    /// The cursor of the alt screen while it is active.
    fn alt_screen_cursor(&self) -> Option<CursorState>;
    /// The terminal modes input encoding needs (spec §5.7).
    fn modes(&self) -> Modes;
    /// The session title (spec §8.1).
    fn title(&self) -> Option<&str>;
    /// The innermost shell's working directory as it reported it, with its trust label.
    fn cwd(&self) -> Option<Labeled<&str>>;
    /// The segmentation state (spec §5.4).
    fn segmentation(&self) -> SegState;
    /// Current PTY size as `(cols, rows)`.
    fn size(&self) -> (u16, u16);
    /// Memory held, for the session budget (spec §5.6).
    fn memory(&self) -> EngineMemory;
    /// Removes a closed block, its descendants, and their histories (spec §5.6 budgets).
    fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError>;
}

impl<V: VtScreen, S: RowStore + Default> EngineAccess for SessionEngine<V, S> {
    fn document(&self) -> &Document {
        SessionEngine::document(self)
    }

    fn revision(&self) -> u64 {
        SessionEngine::revision(self)
    }

    fn rows(&mut self, block: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        SessionEngine::rows(self, block, cols, first, max)
    }

    fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64> {
        SessionEngine::row_count(self, block, cols)
    }

    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        SessionEngine::cursor(self)
    }

    fn alt_screen_rows(&self) -> Option<Vec<Row>> {
        SessionEngine::alt_screen_rows(self)
    }

    fn alt_screen_cursor(&self) -> Option<CursorState> {
        SessionEngine::alt_screen_cursor(self)
    }

    fn modes(&self) -> Modes {
        SessionEngine::modes(self)
    }

    fn title(&self) -> Option<&str> {
        SessionEngine::title(self)
    }

    fn cwd(&self) -> Option<Labeled<&str>> {
        SessionEngine::cwd(self)
    }

    fn segmentation(&self) -> SegState {
        SessionEngine::segmentation(self)
    }

    fn size(&self) -> (u16, u16) {
        SessionEngine::size(self)
    }

    fn memory(&self) -> EngineMemory {
        SessionEngine::memory(self)
    }

    fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError> {
        SessionEngine::evict(self, block)
    }
}

/// The verifier of one session's verified channel (ADR-008 Amendment B): the engine's
/// [`MarkerVerifier`], plus the one thing only the session runtime knows — that the shell is
/// gone.
pub trait SessionVerifier: MarkerVerifier {
    /// The shell has exited and every byte read up to that moment has been checked: nothing
    /// that arrives from now on comes from it. An implementation over `console-shell`'s
    /// session state forgets its secrets here and rejects every later payload.
    fn revoke(&mut self);
}

impl SessionVerifier for RejectAll {
    fn revoke(&mut self) {}
}

/// What a [`VerifierFactory`] is told about the shell that was started with integration.
#[derive(Debug, Clone, Copy)]
pub struct IntegratedLaunch<'a> {
    /// The session.
    pub session: console_domain::TerminalSessionId,
    /// The secret this session handed to `console_shell::plan_injection`, and so to the
    /// shell's initial environment and nowhere else. Its `Debug` output is redacted.
    pub token: &'a console_shell::Nonce,
    /// Process id of the program that was started (on Windows a launcher such as Git's
    /// `bin\bash.exe` is that program; the shell is then its child).
    pub pid: u32,
    /// What the injection plan said the shell can report.
    pub level: console_shell::IntegrationLevel,
}

/// Makes the verifier of a session that was started with shell integration (spec §5.4 rule 2,
/// ADR-008). One factory serves every session of a daemon.
///
/// It is called on the session's worker thread, once, right after the integrated spawn
/// succeeded and before the first output byte is parsed. Sessions that start without
/// integration (an unknown shell, or the plain fallback) never reach it: they reject every
/// payload of the verified channel.
pub trait VerifierFactory: Send + Sync + 'static {
    /// The verifier for the shell described by `launch`.
    fn verifier(&self, launch: &IntegratedLaunch<'_>) -> Box<dyn SessionVerifier>;
}

/// The verifier slot of an engine that is created before its shell is started.
///
/// The engine exists first, so that a session that fails to start still has a (empty)
/// document; which verifier it gets is known only after the launch (the integrated one, or
/// none after the plain fallback of ADR-008 Amendment B). Until [`set`](Self::set) is called
/// every payload is rejected. Both halves live on the worker thread.
#[derive(Clone)]
pub(crate) struct VerifierSlot(Rc<RefCell<Box<dyn SessionVerifier>>>);

impl VerifierSlot {
    pub(crate) fn new() -> VerifierSlot {
        VerifierSlot(Rc::new(RefCell::new(Box::new(RejectAll))))
    }

    /// Installs the session's verifier.
    pub(crate) fn set(&self, verifier: Box<dyn SessionVerifier>) {
        *self.0.borrow_mut() = verifier;
    }

    /// Tells the verifier that the shell is gone.
    pub(crate) fn revoke(&self) {
        self.0.borrow_mut().revoke();
    }
}

impl MarkerVerifier for VerifierSlot {
    fn verify(&mut self, payload: &str) -> Verification {
        // The engine calls this from `feed`; `set` and `revoke` run between feeds on the same
        // thread, so the slot is never borrowed twice.
        self.0.borrow_mut().verify(payload)
    }
}
