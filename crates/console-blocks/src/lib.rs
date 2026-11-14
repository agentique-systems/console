//! Block documents and segmentation (spec §5.3–§5.5, §12: `console-blocks`).
//!
//! Platform-neutral and free of I/O: no `cfg(target_os)` logic (spec §11.1 rule 4, §12).
//! Nothing here reads a clock. Segmentation and the document parse no escape sequences and
//! own no VT screen; block content is stored only by [`history`]. The [`engine`] module is
//! where they meet the marker scanner, the session's VT screen, and the per-block row stores.
//!
//! # What is here
//!
//! - [`Segmenter`]: the segmentation state machine of spec §5.4. It turns one session's
//!   ordered stream of [`SegInput`]s (output byte counts, shell markers, alt-screen toggles,
//!   clears, idle timeout, session end) into [`SegAction`]s.
//! - [`Document`]: the ordered block document those actions build.
//! - [`engine::SessionEngine`]: the pipeline of spec §5.3 for one session, from PTY output
//!   bytes to ordered document changes, rows per block, and replies for the PTY.
//!
//! ```
//! use console_blocks::{Document, MarkerKind, SegInput, SegLimits, Segmenter, ShellMarker};
//! use console_domain::{BlockId, DocumentId, ResourceId, Timestamp};
//!
//! let mut segmenter = Segmenter::new(SegLimits::default(), BlockId::new);
//! let mut document = Document::new(DocumentId::new(), ResourceId::new());
//! let mut actions = Vec::new();
//! let output = |len| SegInput::Output { len, cursor_at_line_start: true, draws: true };
//! for input in [
//!     SegInput::Marker(ShellMarker::new(MarkerKind::PromptStart, true)),
//!     output(2),
//!     SegInput::Marker(ShellMarker::new(MarkerKind::OutputStart, true)),
//!     output(6),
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
//! Blocks are listed in document order; `⟶` shows `parent`.
//!
//! | Stream | Blocks |
//! |---|---|
//! | no markers | `GenericOutput`, split after each full clear and each idle timeout |
//! | `A` prompt `B` typing `C` output `D` | `Prompt` · `Command` ⟶ `TerminalOutput` |
//! | bytes after `D`, before the next `A` | `GenericOutput` |
//! | `C` … `A` (no `D`) | `Command` and its `TerminalOutput` close `Interrupted`, exit unknown |
//! | prompt-level shell (cmd.exe): `A` prompt `B` echo and output `D` | `Prompt` · `Command` ⟶ `TerminalOutput` (holds the echoed line and the output); exit unknown, no command text |
//! | another shell during a command | outer `Command` ⟶ inner `Prompt`, inner `Command` ⟶ `TerminalOutput`, … |
//! | alt screen during a command | nothing new: bytes go to the alt-screen context |
//!
//! `Prompt` and `GenericOutput` blocks open with their first byte, so a prompt that shows
//! nothing leaves no block (ADR-021 §5). A command's `TerminalOutput` opens with the
//! command (spec §5.5 item 1).
//!
//! Exactly one region is active for routing: the innermost open one. While an inner shell
//! context exists, the region of the outer shell stays open underneath and receives
//! nothing; the outer shell's next marker closes the inner context.
//!
//! # Rules beyond the specification's text
//!
//! ADR-008 and ADR-021 decide what the specification leaves open; items 5–9 are choices of
//! this crate within them.
//!
//! 1. **Two channels (ADR-008, ADR-021 §1).** A shell is identified by its `aid` and by
//!    the channel of its markers. Verified shell contexts always sit below unverified
//!    ones, and a marker only ever finds contexts of its own channel. So an open-channel
//!    marker can open, close, and label unverified blocks only: it never closes,
//!    interrupts, evicts, or relabels anything a verified shell created, whatever `aid` it
//!    carries and also not through the nesting bound. A verified marker closes the
//!    unverified contexts above its shell; a new verified shell closes all of them.
//! 2. **Prompt-level shells (ADR-021 §2).** `InputStart { prompt_level: true }` declares a
//!    shell that cannot report `C`. Its `B` closes the prompt block and opens the command
//!    block; `D` closes it with exit unknown. Command text is never inferred; the cwd it
//!    reports is attached with the label of its channel.
//! 3. **`clear` typed as a command (ADR-021 §3).** A full clear during a command emits
//!    [`SegAction::ClearActiveScreen`] at once. If nothing is drawn afterwards
//!    ([`SegInput::Output`]'s `draws`), the end of the command also emits
//!    [`SegAction::ScrollPromptToTop`]. Clears while the shell owns the screen (Ctrl-L,
//!    anything between `D` and `A`, and any full clear without integration) scroll at
//!    once.
//! 4. **Payloads (rule 5, ADR-021 §4, §7).** Command text keeps LF and TAB, stores CR LF
//!    as LF, and loses every other C0/C1 control; over the limit it is truncated at a
//!    character boundary. Any loss, including truncation by the sender, sets `lossy`. A
//!    cwd loses all controls and is dropped when over the limit, because a truncated path
//!    is a different path.
//! 5. **`B` is optional.** `C` is accepted after `A` alone. `D` at a prompt (an empty
//!    line) ends the prompt block; a code it carries is dropped with a diagnostic.
//! 6. **Nesting needs a different shell (rule 3).** `A` during a command of the same
//!    shell is a missing `D` (rule 4). If that shell has no `aid`, a missing `D` and a
//!    nested shell on the same channel cannot be told apart: the context stays flat, the
//!    command closes `Interrupted`, and the new prompt is labelled `Unverified`.
//! 7. **A new shell while the outer shell is at a prompt** has no command to nest under:
//!    its blocks are siblings, and the outer prompt block resumes at the outer shell's
//!    next marker.
//! 8. **Metadata without `aid`** (OSC 7 and OSC 9;9 cannot carry one) describes the
//!    innermost shell of its channel; if that shell has an `aid`, the value is labelled
//!    `Unverified`. Segmentation does not de-duplicate a boundary sent on both channels.
//! 9. **Bounds.** At [`SegLimits::max_nesting_depth`] contexts (default 8) a new shell
//!    replaces the innermost context of its channel. Markers cannot start a shell context
//!    during the alt screen (spec §5.7, Scenario E). Session end closes everything and
//!    returns to `NotIntegrated`. Block ids come from the caller (ADR-021 §6).
//!
//! # Rule-to-test map
//!
//! Tests are in `tests/behaviour.rs` unless a file is named.
//!
//! | Rule | Tests |
//! |---|---|
//! | §5.4 states | `not_integrated_output_goes_to_generic_blocks_split_on_clear_and_idle`, `integrated_cycle_yields_prompt_command_output_then_next_prompt` |
//! | rule 1 | `every_action_is_a_document_change` |
//! | rule 2, ADR-021 §1 | `unverified_markers_label_blocks_and_metadata_unverified`, `verified_and_unverified_metadata_never_upgrade_each_other`, `an_unverified_marker_never_closes_a_verified_command`, `an_unverified_marker_with_a_verified_shells_aid_cannot_touch_its_blocks`, `interleaved_verified_and_unverified_streams_never_upgrade_trust`, `the_nesting_bound_never_evicts_a_verified_shell`, `remote_shell_blocks_are_labelled_unverified_scenario_l`; `tests/properties.rs` compares every run with the same run without open-channel markers |
//! | rule 3 | `a_different_aid_during_a_command_nests_under_that_command`, `the_inner_shells_command_end_closes_inner_blocks_only`, `the_outer_shells_command_end_closes_everything_nested_inside`, `without_aid_a_conflicting_prompt_start_is_innermost_wins_and_unverified` |
//! | rule 4 | `missing_d_closes_command_interrupted_at_next_prompt`, `out_of_order_markers_are_ignored_with_a_diagnostic_and_output_stays_visible` |
//! | rule 5, ADR-021 §4, §7 | `oversized_and_control_laden_payloads_are_bounded`, `command_text_keeps_line_feeds_and_tabs_and_loses_other_controls`, `a_command_line_truncated_by_its_sender_is_lossy`, `nesting_depth_is_bounded`, `an_overlong_aid_is_ignored` |
//! | rule 6 | `metadata_exists_only_when_a_marker_carried_it`; `tests/properties.rs` |
//! | §5.5 item 3, Scenario F | `output_without_trailing_newline_ends_the_block_and_the_next_prompt_is_a_new_block` |
//! | §5.5 item 4, Scenario M, ADR-021 §3 | `clear_typed_as_a_command_scrolls_the_next_prompt_to_the_top_scenario_m`, `clear_at_the_prompt_scrolls_and_deletes_nothing`, `a_clear_followed_by_more_output_only_clears_that_block` |
//! | §5.5 item 5 | `output_between_commands_goes_to_generic_output`, `output_while_editing_goes_to_the_prompt_block` |
//! | §5.7, Scenario E | `alt_screen_inside_a_command_yields_exactly_one_command_block_scenario_e`, `alt_screen_without_integration_keeps_the_generic_block` |
//! | ADR-021 §2 | `a_prompt_level_shell_gets_command_blocks_with_exit_unknown`, `a_shell_started_from_a_prompt_level_shell_nests_under_its_command` |
//! | ADR-021 §5 | `prompts_that_show_nothing_leave_no_block`, `closed_blocks_can_be_evicted_while_the_session_continues` |
//! | ADR-021 §6 | `the_same_inputs_and_ids_replay_to_the_same_document`; `a_recorded_session_replays_exactly` in `tests/properties.rs` |
//! | session end | `session_end_closes_every_open_block` |
//!
//! Not testable in this crate: rule 5 "UTF-8 validated" (payloads arrive as `String`; the
//! scanner validates) and rule 4 "logged at debug level" (this crate emits
//! [`SegAction::Diagnostic`]; the controller logs it).

mod action;
mod document;
mod input;
mod sanitize;
mod segmenter;

pub mod engine;
pub mod history;
pub mod rows;

pub use action::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerTag, SegAction, SegDiagnostic, SegPhase,
    SegState,
};
pub use document::{AltScreen, BlockEntry, CommandRecord, Document, DocumentError};
pub use engine::{
    EngineConfig, EngineError, EngineEvent, EventKind, MarkerVerifier, SessionEngine,
};
pub use history::{BlockHistory, HistoryLimits, HistoryMemory, HistoryOps};
pub use input::{MarkerKind, SegInput, SegLimits, ShellMarker};
pub use rows::{RowStore, SimpleRowStore};
pub use segmenter::Segmenter;
