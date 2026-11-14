//! Outputs of segmentation (spec §5.3, §5.4 rule 1).
//!
//! **Presentation-only.** [`SegAction`] is the complete set of things segmentation can ask
//! for, and every variant is a change to the content document or a hint to its view: open a
//! block, route bytes, close a block, set display metadata, switch the alt-screen context,
//! scroll, clear a block's screen, report a diagnostic. No variant can start a process, touch
//! a file, write to the PTY, or invoke a UI command. That is what makes it safe to accept
//! markers from any source, including remote hosts and nested shells (spec §5.4 rule 1,
//! §13.1). Keep it that way: a new variant must also be a pure document change.

use std::fmt;

use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};

/// A value together with the trust of the marker that supplied it (spec §5.4 rule 2).
///
/// The label always travels with its value. A `Verified` label is never attached to a value
/// that arrived unverified, and an unverified value never replaces a verified one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Labeled<T> {
    /// The value as received (after payload hygiene, spec §5.4 rule 5).
    pub value: T,
    /// Whether the marker that carried it was verified.
    pub trust: Trust,
}

/// What the document must do in response to an input. Actions are applied in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegAction {
    /// Open a new block. It becomes the last block of the document.
    OpenBlock {
        /// The new block's identity.
        id: BlockId,
        /// `Prompt`, `Command`, `TerminalOutput`, or `GenericOutput`.
        kind: BlockKind,
        /// The enclosing `Command` block: a `TerminalOutput` under its command, or an inner
        /// shell's blocks under the outer command (spec §5.4 rule 3).
        parent: Option<BlockId>,
        /// Trust of the boundary that opened the block (spec §5.4 rule 2).
        trust: Trust,
    },
    /// Route the `len` bytes of the current [`crate::SegInput::Output`] to this block's VT
    /// screen. Every output byte is routed exactly once, in order (spec §5.3 invariants).
    RouteOutput {
        /// The innermost open region: a `Prompt`, `TerminalOutput`, or `GenericOutput`
        /// block.
        block: BlockId,
        /// Number of bytes.
        len: usize,
    },
    /// Route the `len` bytes of the current output to the session's alt-screen context
    /// instead of a block (spec §5.7: intermediate TUI frames are not stored in blocks).
    RouteAltScreen {
        /// Number of bytes.
        len: usize,
    },
    /// Close a block. A closed block never changes again (spec §5.3).
    CloseBlock {
        /// The block to close.
        id: BlockId,
        /// `Finished` or `Interrupted`.
        lifecycle: BlockLifecycle,
        /// The block's last output left the cursor away from column 0 (spec §5.5 item 3).
        /// Always `false` for `Command` blocks, which hold no bytes themselves.
        ends_without_newline: bool,
    },
    /// Set one piece of display metadata on an open `Command` block (spec §4.6).
    SetCommandMeta {
        /// The command block.
        block: BlockId,
        /// The value to set.
        meta: CommandMetaUpdate,
        /// Trust of the marker that carried the value (spec §5.4 rule 2).
        trust: Trust,
    },
    /// The session entered its alt-screen context (spec §5.7).
    EnterAltScreen {
        /// The innermost running command, if integration knows one. The command block
        /// stays open and records invocation, duration, and exit status as usual.
        command: Option<BlockId>,
    },
    /// The alt-screen context ended; the timeline returns (spec §5.7).
    LeaveAltScreen,
    /// A clear at the prompt: the view jumps so that the content from here on starts at the
    /// top; earlier blocks stay in the document and stay reachable by scrolling (spec §5.5
    /// item 4, Scenario M). Emitted for a clear while the shell owns the screen, and at the
    /// end of a command that cleared the screen and drew nothing afterwards, which is what
    /// `clear` typed as a command looks like (ADR-021 §3).
    ScrollPromptToTop,
    /// A clear during a command: it affects this block only (spec §5.5 item 4). Emitted at
    /// once, since only the command's end tells whether more output follows.
    ClearActiveScreen {
        /// The running command's output region.
        block: BlockId,
        /// `true` for ED 3 (clear that block's history), `false` for ED 2 (its screen).
        scrollback: bool,
    },
    /// Something was ignored or adjusted. For debug-level logging only (spec §5.4 rule 4);
    /// carries no payload text.
    Diagnostic(SegDiagnostic),
}

/// One field of a command's display metadata (spec §4.6). Only ever built from a marker that
/// carried the value (spec §5.4 rule 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandMetaUpdate {
    /// The command line.
    Command {
        /// The text, cut to the payload limit, with control characters removed except line
        /// feed and tab; CR LF is stored as LF (spec §5.4 rule 5, ADR-021 §4).
        text: String,
        /// `true` when the text is not the whole command: characters were removed, or it
        /// was truncated here or by the sender. A lossy command must not be offered for
        /// rerun as if it were exact.
        lossy: bool,
    },
    /// The working directory when the command started, as text in the session's
    /// environment.
    Cwd(String),
    /// How the command ended: a reported code, or `Unknown` when it ended without one.
    Exit(ExitInfo),
}

/// The marker kinds, without their payloads, for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerTag {
    /// OSC 133 `A`.
    PromptStart,
    /// OSC 133 `B`.
    InputStart,
    /// OSC 133 `C`.
    OutputStart,
    /// OSC 133 `D`.
    CommandEnd,
    /// Command-line metadata.
    CommandLine,
    /// Working-directory metadata.
    Cwd,
}

/// Why a marker had no effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgnoreReason {
    /// `B` or `C` with no prompt open in that shell.
    NoPrompt,
    /// `D` or a command line with no command to end or describe.
    NoCommand,
    /// `A` again before the prompt received any output.
    DuplicatePromptStart,
    /// A new unverified shell at the nesting bound would have had to replace a verified
    /// shell context (ADR-021 §1).
    NestingLimit,
    /// `B` twice.
    DuplicateInputStart,
    /// No known shell on the marker's channel has this `aid`, and this marker cannot start
    /// one. This is also what an open-channel marker gets when only verified shells are
    /// known: it cannot touch them (ADR-021 §1).
    UnknownShell,
    /// The `aid` is longer than [`crate::SegLimits::max_aid_bytes`].
    AidTooLong,
    /// A new shell context cannot start while the alt screen is active (spec §5.7: no
    /// blocks for intermediate frames).
    AltScreenActive,
    /// A cwd longer than the payload limit.
    PayloadTooLong,
    /// Nothing was left after control characters were removed.
    EmptyPayload,
    /// An unverified value would have replaced a verified one.
    WouldReplaceVerified,
    /// The command already has this value.
    AlreadySet,
}

/// The segmentation phases of spec §5.4 "Segmentation states".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegPhase {
    /// No prompt marker seen yet: everything is `GenericOutput`.
    NotIntegrated,
    /// After `A`: the prompt is being drawn.
    PromptStart,
    /// After `B`: the user is editing.
    Input,
    /// After `C`: a command is running.
    Executing,
    /// After `D`: between commands.
    Finished,
}

/// A snapshot of the state machine: the innermost shell's phase plus the alt-screen flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SegState {
    /// Phase of the innermost shell context.
    pub phase: SegPhase,
    /// Whether the alt-screen context is active (spec §5.7).
    pub alt_screen: bool,
    /// Number of shell contexts tracked; never above
    /// [`crate::SegLimits::max_nesting_depth`].
    pub depth: usize,
}

/// A debug-level note about input that was ignored or adjusted (spec §5.4 rule 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegDiagnostic {
    /// A marker arrived out of order, or could not be attributed, and was ignored.
    MarkerIgnored {
        /// Which marker.
        marker: MarkerTag,
        /// Why.
        reason: IgnoreReason,
        /// The innermost shell's phase when it arrived.
        phase: SegPhase,
    },
    /// A payload was kept in altered form: control characters removed, or truncated.
    PayloadAltered {
        /// Which marker carried it.
        marker: MarkerTag,
    },
    /// `A` arrived while a command was running in a shell without `aid`. Missing `D` and a
    /// nested shell cannot be told apart; the innermost reading won and the new prompt is
    /// labelled `Unverified` although its marker was verified (spec §5.4 rule 3).
    AmbiguousPromptStart,
    /// `D` carried an exit code but there was no command block to attach it to.
    ExitCodeDropped,
    /// A further shell appeared at the nesting limit and replaced the innermost context
    /// (never a verified context for an unverified shell, ADR-021 §1).
    NestingLimitReached {
        /// The limit in force.
        limit: usize,
    },
    /// An alt-screen toggle that did not change anything (enter while active, or leave
    /// while inactive).
    AltScreenToggleIgnored {
        /// The toggle that was ignored.
        entered: bool,
    },
}

impl fmt::Display for SegDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SegDiagnostic::MarkerIgnored { marker, reason, phase } => {
                write!(f, "marker {marker:?} ignored in phase {phase:?}: {reason:?}")
            }
            SegDiagnostic::PayloadAltered { marker } => {
                write!(f, "payload of marker {marker:?} was sanitized or truncated")
            }
            SegDiagnostic::AmbiguousPromptStart => {
                f.write_str("prompt start during a command without aid: labelled unverified")
            }
            SegDiagnostic::ExitCodeDropped => {
                f.write_str("command end carried an exit code but no command was open")
            }
            SegDiagnostic::NestingLimitReached { limit } => {
                write!(f, "nesting limit {limit} reached: innermost shell context replaced")
            }
            SegDiagnostic::AltScreenToggleIgnored { entered } => {
                write!(f, "alt-screen toggle ignored (entered: {entered})")
            }
        }
    }
}
