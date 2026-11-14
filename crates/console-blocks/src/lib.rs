//! Block documents and segmentation (spec §5.3–§5.5, §12: `console-blocks`).
//!
//! Platform-neutral and free of I/O: no `cfg(target_os)` logic (spec §11.1 rule 4, §12).
//! Nothing here parses escape sequences, owns a VT screen, or stores content bytes.
//!
//! # What is here
//!
//! - [`Segmenter`]: the segmentation state machine of spec §5.4. It turns one session's
//!   ordered stream of [`SegInput`]s (output byte counts, shell markers, alt-screen toggles,
//!   clears, idle timeout, session end) into [`SegAction`]s.
//! - [`Document`]: the ordered block document those actions build.
//!
//! ```
//! use console_blocks::{Document, MarkerKind, SegInput, SegLimits, Segmenter, ShellMarker};
//! use console_domain::{DocumentId, ResourceId, Timestamp};
//!
//! let mut segmenter = Segmenter::new(SegLimits::default());
//! let mut document = Document::new(DocumentId::new(), ResourceId::new());
//! let mut actions = Vec::new();
//! for input in [
//!     SegInput::Marker(ShellMarker::new(MarkerKind::PromptStart, true)),
//!     SegInput::Output { len: 2, cursor_at_line_start: false },
//!     SegInput::Marker(ShellMarker::new(MarkerKind::OutputStart, true)),
//!     SegInput::Output { len: 6, cursor_at_line_start: true },
//!     SegInput::Marker(ShellMarker::new(MarkerKind::CommandEnd { exit: Some(0) }, true)),
//! ] {
//!     actions.clear();
//!     segmenter.handle(input, &mut actions);
//!     for action in &actions {
//!         document.apply(action, Timestamp(0)).expect("segmenter actions always apply");
//!     }
//! }
//! assert_eq!(document.len(), 3); // Prompt, Command, TerminalOutput
//! ```
//!
//! # Markers are presentation-only (spec §5.4 rule 1, §13.1)
//!
//! [`SegAction`] is the whole vocabulary of effects, and every variant is a document change
//! or a view hint. No variant can run anything, read or write a file, write to the PTY, or
//! invoke a UI command. That is why markers are accepted from any source.
//!
//! # Block shapes
//!
//! Blocks are listed in document order; indentation shows `parent`.
//!
//! | Stream | Blocks |
//! |---|---|
//! | no markers | `GenericOutput`, split after each full clear and each idle timeout |
//! | `A` prompt `B` typing `C` output `D` | `Prompt` · `Command` ⟶ `TerminalOutput` |
//! | bytes after `D`, before the next `A` | `GenericOutput` |
//! | `C` … `A` (no `D`) | `Command` and its `TerminalOutput` close `Interrupted`, exit unknown |
//! | cmd.exe: `D` `A` cwd prompt `B` typing output `D` … | one `Prompt` per cycle holding prompt, typed line, and output; no `Command` |
//! | inner shell (other `aid`) during a command | outer `Command` ⟶ `TerminalOutput`, inner `Prompt`, inner `Command` ⟶ `TerminalOutput`, … |
//! | alt screen during a command | nothing new: bytes go to the alt-screen context |
//!
//! At most one terminal region (`Prompt`, `TerminalOutput`, `GenericOutput`) is open at a
//! time, and each region is one contiguous run of the stream. When an inner shell starts
//! during a command, the outer command's `TerminalOutput` closes, and output is attributed
//! to the inner shell's blocks until the outer shell's next marker says the inner shell is
//! gone. The outer `Command` block itself stays open throughout.
//!
//! # Where the specification leaves a choice
//!
//! These are the readings implemented here. Each is a candidate for an ADR.
//!
//! 1. **Shells without `C` (cmd.exe).** The state machine cannot see the line being
//!    accepted, so a command's output stays in the `Prompt` block (spec §5.5 item 5), and
//!    `D` at a prompt closes that block `Finished`. No `Command` block is created: there
//!    is no command text and no exit code, and inventing an empty command block for every
//!    prompt (including an empty Enter) would claim more than was received (rule 6). The
//!    cwd such a shell reports has no command to attach to; it is available from
//!    [`Segmenter::cwd`]. An exit code on such a `D` is dropped with a diagnostic.
//! 2. **`B` is optional.** `C` is accepted after `A` alone; several integrations never
//!    send `B`. `C` is out of order only when no prompt is open.
//! 3. **`A` at an open prompt** (prompt redraw, Ctrl-C at the prompt) closes the prompt
//!    block and opens a new one (spec §5.5 item 3: the next prompt always starts a new
//!    block), unless the open prompt received nothing yet: then the block is reused and
//!    the marker is reported as a duplicate, so doubled markers leave no empty blocks.
//! 4. **`clear` typed as a command** emits its ED 2/3 between `C` and `D`, that is, during
//!    a command, not "in the Prompt state". The rule for commands applies literally:
//!    [`SegAction::ClearActiveScreen`] for that block only, and no
//!    [`SegAction::ScrollPromptToTop`]. Scenario M then needs a rule above this crate (for
//!    example: anchor the viewport at a block whose screen was cleared). Clears issued by
//!    the shell itself (Ctrl-L, or anything between `D` and `A`) scroll the prompt to the
//!    top.
//! 5. **Clear without integration** closes the `GenericOutput` block (spec §5.4) and also
//!    emits `ScrollPromptToTop`, so the cleared content scrolls out of view as it would in
//!    a plain terminal while staying in history.
//! 6. **A shell is identified by its `aid` and its channel** (rule 3, ADR-008). An injected
//!    shell reports boundaries on the verified channel only, so a marker on the open
//!    channel is never from that shell, whatever `aid` it carries (a remote shell's PID
//!    may equal the local one, and an `aid` can be forged). Verified and unverified
//!    streams therefore interleave without touching each other's blocks: an unverified
//!    marker cannot close, move, or relabel a verified shell's blocks, and a shell on the
//!    open channel never holds a `Verified` value. Trust cannot upgrade by construction.
//! 7. **Nesting needs a different shell** (rule 3). `A` during a command of the *same*
//!    shell is a missing `D` (rule 4). When that shell has no `aid`, a missing `D` and a
//!    nested shell on the same channel cannot be told apart: the innermost reading wins
//!    (one flat shell context, the open command closes `Interrupted`) and the new prompt
//!    is labelled `Unverified` even if its marker was verified.
//! 8. **A new shell while the outer shell is at a prompt** (the outer shell sends no `C`,
//!    or a forged `A`): there is no command to nest under, so the new shell's blocks are
//!    siblings of the outer shell's. The outer context is kept and resumes at its next
//!    accepted marker, which also closes whatever the inner shell left open.
//! 9. **Markers that match no known shell.** `A` starts a new shell context; any other
//!    boundary marker is ignored. A metadata marker without `aid` (OSC 7 and OSC 9;9
//!    cannot carry one) describes the innermost context and is labelled `Unverified`
//!    unless that context also has no `aid` and speaks on the same channel.
//! 10. **One boundary, one channel.** Segmentation does not de-duplicate across channels.
//!     A shell that reports the same boundary on both (fish's native OSC 133 next to
//!     Console's injected markers) gets a second, unverified context for the open-channel
//!     copies. Suppressing one copy is the integration script's or the controller's job.
//! 11. **Nesting bound.** At [`SegLimits::max_nesting_depth`] contexts (default 8), a
//!     further shell replaces the innermost context rather than nesting deeper or being
//!     ignored, so segmentation keeps working at the bound.
//! 12. **Markers during the alt screen** are processed for shells already known (so a
//!     command that ends without leaving the alt screen still closes), but cannot start a
//!     new shell context: a full-screen program relaying another shell's markers creates
//!     no blocks (spec §5.7, Scenario E).
//! 13. **Payload limits** (rule 5). Control characters (Unicode Cc, including newline and
//!     tab) are removed. A command line over the limit is truncated at a character
//!     boundary; either alteration sets the `lossy` flag so the text is never mistaken
//!     for the exact command. A cwd over the limit is dropped, because a truncated path is
//!     a different path.
//! 14. **Trust of blocks without a marker of their own.** `GenericOutput` without
//!     integration is `Unverified` (no verified boundary exists); between commands it
//!     takes the trust of the `D` before it.
//! 15. **Session end** closes everything and returns to `NotIntegrated`; prompts and
//!     generic output close `Finished`, a running command `Interrupted`.

mod action;
mod document;
mod input;
mod sanitize;
mod segmenter;

pub use action::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerTag, SegAction, SegDiagnostic, SegPhase,
    SegState,
};
pub use document::{AltScreen, BlockEntry, CommandRecord, Document, DocumentError};
pub use input::{MarkerKind, SegInput, SegLimits, ShellMarker};
pub use segmenter::Segmenter;
