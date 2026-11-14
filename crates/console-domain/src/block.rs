//! Block vocabulary for content documents (spec §5.1, §5.2, §4.6).
//!
//! A surface's content document is an ordered sequence of typed blocks. This module holds
//! the types every component agrees on: kinds, the envelope, provenance, trust, lifecycle,
//! and command metadata. Payload storage and the document itself live in `console-blocks`
//! and `console-store`.

use crate::env::EnvPath;
use crate::ids::{BlockId, DocumentId, TerminalSessionId};

/// Milliseconds since the Unix epoch, UTC. The domain crate never reads a clock; callers
/// supply timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(pub u64);

/// The block kinds Console v1 knows (spec §5.2). Kinds travel as stable string IDs so that
/// a newer producer never breaks an older reader: an unknown ID is rendered as an
/// [`BlockKind::Error`] block with its fallback text (spec §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockKind {
    /// Prompt and in-progress input region. Mutable while editing.
    Prompt,
    /// Command identity and execution metadata; parent of its output region.
    Command,
    /// VT-compatible output region of a command: a grid while active, compact afterwards.
    TerminalOutput,
    /// Output with no reliable boundaries (no integration, or between commands).
    GenericOutput,
    /// Markdown or plain formatted text.
    Text,
    /// Raster image with dimensions and alt text.
    Image,
    /// Typed, sortable table.
    Table,
    /// Parse failures, unsupported payloads, diagnostics.
    Error,
}

impl BlockKind {
    /// Every kind, in declaration order.
    pub const ALL: [BlockKind; 8] = [
        BlockKind::Prompt,
        BlockKind::Command,
        BlockKind::TerminalOutput,
        BlockKind::GenericOutput,
        BlockKind::Text,
        BlockKind::Image,
        BlockKind::Table,
        BlockKind::Error,
    ];

    /// The stable wire and storage ID of this kind, e.g. `console.table`.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            BlockKind::Prompt => "console.prompt",
            BlockKind::Command => "console.command",
            BlockKind::TerminalOutput => "console.terminal_output",
            BlockKind::GenericOutput => "console.generic_output",
            BlockKind::Text => "console.text",
            BlockKind::Image => "console.image",
            BlockKind::Table => "console.table",
            BlockKind::Error => "console.error",
        }
    }

    /// Looks a kind up by its ID. `None` for IDs this build does not know.
    #[must_use]
    pub fn from_id(id: &str) -> Option<BlockKind> {
        BlockKind::ALL.into_iter().find(|kind| kind.id() == id)
    }

    /// True for the kinds that hold terminal bytes routed through a VT screen.
    #[must_use]
    pub fn is_terminal_region(self) -> bool {
        matches!(self, BlockKind::Prompt | BlockKind::TerminalOutput | BlockKind::GenericOutput)
    }
}

/// Whether a piece of metadata is known to come from Console's own injected integration
/// (spec §5.4 rule 2, §13.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trust {
    /// Arrived on the locally injected channel with the per-session nonce.
    Verified,
    /// Everything else: remote markers, natively emitted markers, echoed sequences.
    /// Shown, but labeled.
    Unverified,
}

/// Where a block's content came from (spec §5.2 `ContentOrigin`). Provenance is visible in
/// the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentOrigin {
    /// Bytes or markers from a terminal session.
    Shell {
        /// The session that produced the content.
        session: TerminalSessionId,
    },
    /// A typed payload submitted over CROP (spec §8.2).
    RichOutput {
        /// The session whose capability token was presented.
        session: TerminalSessionId,
        /// The producer's process ID, when the platform reports it.
        producer_pid: Option<u32>,
    },
}

/// Lifecycle of a block (spec §5.2 `BlockLifecycle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockLifecycle {
    /// Still receiving content.
    Active,
    /// Completed normally. Immutable except for reflow (spec §5.3).
    Finished,
    /// Ended without its closing marker, or its session ended (spec §5.4 rule 4).
    Interrupted,
}

impl BlockLifecycle {
    /// True once the block can no longer change.
    #[must_use]
    pub fn is_closed(self) -> bool {
        !matches!(self, BlockLifecycle::Active)
    }

    /// Whether a block may move from `self` to `next`: only an active block can close, and
    /// a closed block never reopens.
    #[must_use]
    pub fn can_become(self, next: BlockLifecycle) -> bool {
        matches!(self, BlockLifecycle::Active) && next.is_closed()
    }
}

/// The metadata every block carries (spec §5.2 "Block envelope").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockEnvelope {
    /// Stable identity.
    pub id: BlockId,
    /// The document the block belongs to.
    pub document_id: DocumentId,
    /// Parent block, e.g. a `TerminalOutput` under its `Command`, or an inner shell's
    /// blocks under the outer command (spec §5.4 rule 3).
    pub parent: Option<BlockId>,
    /// What the block is.
    pub kind: BlockKind,
    /// Version of the payload schema for this kind.
    pub schema_version: u32,
    /// Where the content came from.
    pub origin: ContentOrigin,
    /// Whether the block's boundaries and metadata are verified.
    pub trust: Trust,
    /// Lifecycle state.
    pub lifecycle: BlockLifecycle,
    /// When the block was opened.
    pub created_at: Timestamp,
    /// When the block last changed.
    pub updated_at: Timestamp,
    /// Bumped on every change; clients cache by `(id, revision)` (spec §7.2).
    pub revision: u64,
}

/// How a command ended, as reported by the shell. Never inferred (spec §5.4 rule 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitInfo {
    /// The shell reported this exit code.
    Code(i32),
    /// The command ended but no exit code was received (e.g. cmd.exe, or a missing `D`).
    Unknown,
}

/// The state a command block shows (spec §4.6). Always conveyed with icon and text, never
/// colour alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandStatus {
    /// Still executing.
    Running,
    /// Ended with exit code 0.
    Succeeded,
    /// Ended with a non-zero exit code.
    Failed,
    /// Closed without its end marker.
    Interrupted,
    /// Ended, exit code not known.
    Unknown,
}

/// Execution metadata of a `Command` block (spec §4.6).
///
/// Every field is `None` until the shell integration supplies it. Console MUST NOT infer
/// command text or exit codes from visible prompt text (spec §4.6, §5.4 rule 6).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandMeta {
    /// The command line exactly as received from the integration channel.
    pub command: Option<String>,
    /// Working directory when the command started, in the session's environment.
    pub cwd: Option<EnvPath>,
    /// When output started (OSC 133 `C`).
    pub started_at: Option<Timestamp>,
    /// When the command ended (OSC 133 `D`, or the closing event).
    pub ended_at: Option<Timestamp>,
    /// How it ended; `None` while running.
    pub exit: Option<ExitInfo>,
}

impl CommandMeta {
    /// The status to display for a command block in the given lifecycle state.
    #[must_use]
    pub fn status(&self, lifecycle: BlockLifecycle) -> CommandStatus {
        match (lifecycle, self.exit) {
            (BlockLifecycle::Active, _) => CommandStatus::Running,
            (BlockLifecycle::Interrupted, _) => CommandStatus::Interrupted,
            (BlockLifecycle::Finished, Some(ExitInfo::Code(0))) => CommandStatus::Succeeded,
            (BlockLifecycle::Finished, Some(ExitInfo::Code(_))) => CommandStatus::Failed,
            (BlockLifecycle::Finished, Some(ExitInfo::Unknown) | None) => CommandStatus::Unknown,
        }
    }

    /// Duration in milliseconds, when both ends are known and ordered.
    #[must_use]
    pub fn duration_ms(&self) -> Option<u64> {
        let (start, end) = (self.started_at?, self.ended_at?);
        end.0.checked_sub(start.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_ids_are_unique_stable_and_round_trip() {
        let ids: Vec<&str> = BlockKind::ALL.iter().map(|k| k.id()).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len());
        for kind in BlockKind::ALL {
            assert!(kind.id().starts_with("console."));
            assert_eq!(BlockKind::from_id(kind.id()), Some(kind));
        }
        // Part of the wire and storage contract (spec §5.2 example "console.table").
        assert_eq!(BlockKind::Table.id(), "console.table");
    }

    #[test]
    fn unknown_kind_ids_are_not_guessed() {
        assert_eq!(BlockKind::from_id("console.chart"), None);
        assert_eq!(BlockKind::from_id("vendor.widget"), None);
        assert_eq!(BlockKind::from_id(""), None);
    }

    #[test]
    fn terminal_regions_are_exactly_the_vt_backed_kinds() {
        let regions: Vec<BlockKind> =
            BlockKind::ALL.into_iter().filter(|k| k.is_terminal_region()).collect();
        assert_eq!(
            regions,
            vec![BlockKind::Prompt, BlockKind::TerminalOutput, BlockKind::GenericOutput]
        );
    }

    #[test]
    fn closed_blocks_never_reopen_or_change_state() {
        use BlockLifecycle::{Active, Finished, Interrupted};
        assert!(Active.can_become(Finished));
        assert!(Active.can_become(Interrupted));
        assert!(!Active.can_become(Active));
        for closed in [Finished, Interrupted] {
            assert!(closed.is_closed());
            for next in [Active, Finished, Interrupted] {
                assert!(!closed.can_become(next), "{closed:?} -> {next:?}");
            }
        }
    }

    #[test]
    fn command_status_follows_lifecycle_and_reported_exit() {
        let mut meta = CommandMeta::default();
        assert_eq!(meta.status(BlockLifecycle::Active), CommandStatus::Running);
        // Finished without any exit information: unknown, never "succeeded".
        assert_eq!(meta.status(BlockLifecycle::Finished), CommandStatus::Unknown);

        meta.exit = Some(ExitInfo::Code(0));
        assert_eq!(meta.status(BlockLifecycle::Finished), CommandStatus::Succeeded);
        meta.exit = Some(ExitInfo::Code(101));
        assert_eq!(meta.status(BlockLifecycle::Finished), CommandStatus::Failed);
        meta.exit = Some(ExitInfo::Unknown);
        assert_eq!(meta.status(BlockLifecycle::Finished), CommandStatus::Unknown);

        // A block closed without its end marker is interrupted whatever else is known.
        assert_eq!(meta.status(BlockLifecycle::Interrupted), CommandStatus::Interrupted);
        // While active, a stale exit value never shows as a result.
        assert_eq!(meta.status(BlockLifecycle::Active), CommandStatus::Running);
    }

    #[test]
    fn duration_needs_both_ends_in_order() {
        let mut meta = CommandMeta::default();
        assert_eq!(meta.duration_ms(), None);
        meta.started_at = Some(Timestamp(1_000));
        assert_eq!(meta.duration_ms(), None);
        meta.ended_at = Some(Timestamp(3_500));
        assert_eq!(meta.duration_ms(), Some(2_500));
        meta.ended_at = Some(Timestamp(500));
        assert_eq!(meta.duration_ms(), None);
    }

    #[test]
    fn command_metadata_starts_empty() {
        // Spec §5.4 rule 6: nothing is claimed until it is received.
        let meta = CommandMeta::default();
        assert_eq!(meta.command, None);
        assert_eq!(meta.exit, None);
        assert_eq!(meta.cwd, None);
    }
}
