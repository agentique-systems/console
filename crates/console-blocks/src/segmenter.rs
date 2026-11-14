//! The segmentation state machine (spec §5.4 "Segmentation states" and rules 1–6, §5.5
//! items 3–5, §5.7).
//!
//! See the crate documentation for the block shapes each shell produces and for the points
//! where the specification leaves a choice.

use std::mem;

use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};

use crate::action::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerTag, SegAction, SegDiagnostic, SegPhase,
    SegState,
};
use crate::input::{MarkerKind, SegInput, SegLimits, ShellMarker};
use crate::sanitize;

/// An open terminal region: the one block that receives output right now.
#[derive(Debug)]
struct Region {
    id: BlockId,
    /// Whether any byte was routed to it.
    touched: bool,
    /// Whether its last output left the cursor away from column 0.
    mid_line: bool,
}

/// A command line received before `C`, waiting for its command block.
#[derive(Debug)]
struct PendingText {
    text: String,
    lossy: bool,
    trust: Trust,
}

/// A running command: its block and, unless an inner shell took over, its output region.
#[derive(Debug)]
struct OpenCommand {
    id: BlockId,
    trust: Trust,
    output: Option<Region>,
    /// Trust of the command text already set on the block, if any.
    text_trust: Option<Trust>,
}

/// Where one shell is in its prompt cycle. Regions are `None` while an inner shell context
/// owns the output, and are opened again lazily if this shell receives bytes.
#[derive(Debug)]
enum ShellState {
    /// After `A` (and `B` once `input_started`): the prompt block receives output.
    Prompt { region: Option<Region>, input_started: bool, pending: Option<PendingText> },
    /// After `C`: the command's output region receives output.
    Executing(OpenCommand),
    /// After `D`: output goes to a `GenericOutput` block until the next `A`.
    Finished { generic: Option<Region> },
}

/// One shell context, identified by its `aid` (spec §5.4 rule 3) and by the channel its
/// markers arrive on (ADR-008).
#[derive(Debug)]
struct Frame {
    aid: Option<String>,
    /// The channel this shell speaks on: `Verified` for Console's injected integration,
    /// `Unverified` for the open channel. An injected shell reports its boundaries on the
    /// verified channel only (ADR-008), so a marker on the other channel is never from this
    /// shell, whatever `aid` it claims.
    channel: Trust,
    /// The outer command block this shell's blocks nest under.
    parent: Option<BlockId>,
    state: ShellState,
    /// Trust of the last boundary marker accepted for this shell; labels regions that are
    /// opened lazily.
    boundary_trust: Trust,
    /// The shell's last reported working directory; attached to each command at `C`.
    cwd: Option<Labeled<String>>,
}

/// A cwd reported before any prompt marker; adopted by the first shell context.
#[derive(Debug)]
struct EarlyCwd {
    aid: Option<String>,
    cwd: Labeled<String>,
}

/// The segmentation state machine of spec §5.4.
///
/// Feed it every [`SegInput`] of one session in stream order and apply the [`SegAction`]s it
/// appends, in order, to that session's [`crate::Document`]. It holds no content and does no
/// I/O. Its memory is bounded by [`SegLimits`]: at most `max_nesting_depth` shell contexts,
/// each with an `aid` of at most `max_aid_bytes` and two payloads of at most
/// `max_payload_bytes`.
///
/// It never fails: unexpected input is ignored with a [`SegDiagnostic`], and output is always
/// routed somewhere visible (spec §5.4 rule 4).
#[derive(Debug)]
pub struct Segmenter {
    limits: SegLimits,
    /// Shell contexts, outermost first. Empty while not integrated.
    frames: Vec<Frame>,
    /// The open `GenericOutput` block while not integrated.
    loose: Option<Region>,
    alt_screen: bool,
    early_cwd: Option<EarlyCwd>,
}

fn trust_of(verified: bool) -> Trust {
    if verified { Trust::Verified } else { Trust::Unverified }
}

fn open_region(
    kind: BlockKind,
    parent: Option<BlockId>,
    trust: Trust,
    out: &mut Vec<SegAction>,
) -> Region {
    let id = BlockId::new();
    out.push(SegAction::OpenBlock { id, kind, parent, trust });
    Region { id, touched: false, mid_line: false }
}

fn close_region(region: Region, lifecycle: BlockLifecycle, out: &mut Vec<SegAction>) {
    out.push(SegAction::CloseBlock {
        id: region.id,
        lifecycle,
        ends_without_newline: region.mid_line,
    });
}

fn close_region_if_open(region: Option<Region>, out: &mut Vec<SegAction>) {
    if let Some(region) = region {
        close_region(region, BlockLifecycle::Finished, out);
    }
}

/// Closes a command: its output region first, then the exit record, then the block itself.
fn close_command(
    command: OpenCommand,
    lifecycle: BlockLifecycle,
    exit: ExitInfo,
    exit_trust: Trust,
    out: &mut Vec<SegAction>,
) {
    if let Some(region) = command.output {
        close_region(region, lifecycle, out);
    }
    out.push(SegAction::SetCommandMeta {
        block: command.id,
        meta: CommandMetaUpdate::Exit(exit),
        trust: exit_trust,
    });
    out.push(SegAction::CloseBlock { id: command.id, lifecycle, ends_without_newline: false });
}

/// Closes whatever a shell context still has open because the shell is gone: a running
/// command is `Interrupted` with exit unknown (spec §5.4 rule 4), anything else is `Finished`.
fn close_frame(frame: Frame, out: &mut Vec<SegAction>) {
    match frame.state {
        ShellState::Prompt { region, .. } => close_region_if_open(region, out),
        ShellState::Executing(command) => close_command(
            command,
            BlockLifecycle::Interrupted,
            ExitInfo::Unknown,
            Trust::Unverified,
            out,
        ),
        ShellState::Finished { generic } => close_region_if_open(generic, out),
    }
}

/// Replaces `slot` unless that would put an unverified value over a verified one.
fn merge_labeled(slot: &mut Option<Labeled<String>>, value: String, trust: Trust) -> bool {
    let keeps_verified =
        trust == Trust::Unverified && slot.as_ref().is_some_and(|old| old.trust == Trust::Verified);
    if keeps_verified {
        return false;
    }
    *slot = Some(Labeled { value, trust });
    true
}

impl Segmenter {
    /// Creates a state machine in the `NotIntegrated` state (spec §5.4).
    #[must_use]
    pub fn new(limits: SegLimits) -> Self {
        Self { limits, frames: Vec::new(), loose: None, alt_screen: false, early_cwd: None }
    }

    /// The current state: the innermost shell's phase, the alt-screen flag, and the number
    /// of shell contexts (spec §5.4 "Segmentation states").
    #[must_use]
    pub fn state(&self) -> SegState {
        SegState { phase: self.phase(), alt_screen: self.alt_screen, depth: self.frames.len() }
    }

    /// The innermost shell's last reported working directory with its trust label, if it
    /// reported one. This is where a shell without `C` markers (cmd.exe, spec §5.4 table)
    /// keeps its cwd, since it never gets a command block to attach it to.
    #[must_use]
    pub fn cwd(&self) -> Option<Labeled<&str>> {
        let cwd = match self.frames.last() {
            Some(frame) => frame.cwd.as_ref(),
            None => self.early_cwd.as_ref().map(|early| &early.cwd),
        }?;
        Some(Labeled { value: cwd.value.as_str(), trust: cwd.trust })
    }

    /// Handles one input and appends the resulting actions to `out`, in the order they must
    /// be applied. `out` is not cleared.
    ///
    /// Guarantees (spec §5.3 invariants, §5.4 rules 4 and 6):
    /// - every byte of an [`SegInput::Output`] is routed by exactly one `RouteOutput` or
    ///   `RouteAltScreen` in the same call;
    /// - at most one terminal region is open at any time;
    /// - command text and exit codes appear only when a marker carried them.
    pub fn handle(&mut self, input: SegInput, out: &mut Vec<SegAction>) {
        match input {
            SegInput::Output { len, cursor_at_line_start } => {
                self.on_output(len, cursor_at_line_start, out);
            }
            SegInput::Marker(marker) => self.on_marker(marker, out),
            SegInput::AltScreen { entered } => self.on_alt_screen(entered, out),
            SegInput::Clear { scrollback } => self.on_clear(scrollback, out),
            SegInput::IdleTimeout => self.on_idle_timeout(out),
            SegInput::SessionEnded => self.on_session_ended(out),
        }
    }

    fn phase(&self) -> SegPhase {
        match self.frames.last().map(|frame| &frame.state) {
            None => SegPhase::NotIntegrated,
            Some(ShellState::Prompt { input_started: false, .. }) => SegPhase::PromptStart,
            Some(ShellState::Prompt { input_started: true, .. }) => SegPhase::Input,
            Some(ShellState::Executing(_)) => SegPhase::Executing,
            Some(ShellState::Finished { .. }) => SegPhase::Finished,
        }
    }

    fn ignored(&self, marker: MarkerTag, reason: IgnoreReason, out: &mut Vec<SegAction>) {
        out.push(SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
            marker,
            reason,
            phase: self.phase(),
        }));
    }

    /// The reason to report for a marker whose `aid` matches no shell context.
    fn unattributed(&self, when_not_integrated: IgnoreReason) -> IgnoreReason {
        if self.frames.is_empty() { when_not_integrated } else { IgnoreReason::UnknownShell }
    }

    /// The innermost shell context with exactly this `aid` on this channel (spec §5.4
    /// rule 3, ADR-008). Keying on the channel keeps the two marker streams apart: an
    /// unverified marker can never move, close, or relabel a verified shell's blocks, even
    /// when it carries that shell's `aid`, and the other way round.
    fn find(&self, aid: Option<&str>, channel: Trust) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|frame| frame.aid.as_deref() == aid && frame.channel == channel)
    }

    /// Drops every shell context above `index`: the shell at `index` spoke, so the shells
    /// that ran inside it are gone. Their open blocks close, innermost first.
    fn pop_above(&mut self, index: usize, out: &mut Vec<SegAction>) {
        while self.frames.len() > index + 1 {
            if let Some(frame) = self.frames.pop() {
                close_frame(frame, out);
            }
        }
    }

    // ---- output -------------------------------------------------------------------------

    fn on_output(&mut self, len: usize, cursor_at_line_start: bool, out: &mut Vec<SegAction>) {
        if len == 0 {
            return;
        }
        if self.alt_screen {
            // Spec §5.7: intermediate frames belong to the session's alt-screen context.
            out.push(SegAction::RouteAltScreen { len });
            return;
        }
        let region = self.active_region(out);
        region.touched = true;
        region.mid_line = !cursor_at_line_start;
        let block = region.id;
        out.push(SegAction::RouteOutput { block, len });
    }

    /// The region that receives output now, opened first if there is none
    /// (spec §5.4 states, §5.5 item 5).
    fn active_region(&mut self, out: &mut Vec<SegAction>) -> &mut Region {
        let Some(frame) = self.frames.last_mut() else {
            // Not integrated: no boundary was ever verified.
            return self.loose.get_or_insert_with(|| {
                open_region(BlockKind::GenericOutput, None, Trust::Unverified, out)
            });
        };
        let (parent, trust) = (frame.parent, frame.boundary_trust);
        match &mut frame.state {
            ShellState::Prompt { region, .. } => {
                region.get_or_insert_with(|| open_region(BlockKind::Prompt, parent, trust, out))
            }
            ShellState::Executing(command) => {
                let (id, trust) = (command.id, command.trust);
                command.output.get_or_insert_with(|| {
                    open_region(BlockKind::TerminalOutput, Some(id), trust, out)
                })
            }
            ShellState::Finished { generic } => generic
                .get_or_insert_with(|| open_region(BlockKind::GenericOutput, parent, trust, out)),
        }
    }

    // ---- markers ------------------------------------------------------------------------

    fn on_marker(&mut self, marker: ShellMarker, out: &mut Vec<SegAction>) {
        let ShellMarker { kind, aid, verified } = marker;
        let aid = aid.filter(|aid| !aid.is_empty());
        let trust = trust_of(verified);
        let tag = match &kind {
            MarkerKind::PromptStart => MarkerTag::PromptStart,
            MarkerKind::InputStart => MarkerTag::InputStart,
            MarkerKind::OutputStart => MarkerTag::OutputStart,
            MarkerKind::CommandEnd { .. } => MarkerTag::CommandEnd,
            MarkerKind::CommandLine(_) => MarkerTag::CommandLine,
            MarkerKind::Cwd(_) => MarkerTag::Cwd,
        };
        if aid.as_ref().is_some_and(|aid| aid.len() > self.limits.max_aid_bytes) {
            self.ignored(tag, IgnoreReason::AidTooLong, out);
            return;
        }
        match kind {
            MarkerKind::PromptStart => self.on_prompt_start(aid, trust, out),
            MarkerKind::InputStart => self.on_input_start(aid.as_deref(), trust, out),
            MarkerKind::OutputStart => self.on_output_start(aid.as_deref(), trust, out),
            MarkerKind::CommandEnd { exit } => {
                self.on_command_end(aid.as_deref(), exit, trust, out);
            }
            MarkerKind::CommandLine(text) => {
                self.on_command_line(aid.as_deref(), &text, trust, out);
            }
            MarkerKind::Cwd(path) => self.on_cwd(aid, &path, trust, out),
        }
    }

    /// `A`: a prompt starts (spec §5.4 states; rules 3 and 4; §5.5 item 3).
    fn on_prompt_start(&mut self, aid: Option<String>, trust: Trust, out: &mut Vec<SegAction>) {
        let Some(index) = self.find(aid.as_deref(), trust) else {
            self.start_shell(aid, trust, out);
            return;
        };

        // `A` again before the prompt received anything: keep the block rather than leave
        // an empty one behind. Its trust label does not change.
        let mut duplicate = false;
        if let ShellState::Prompt { region: Some(region), input_started, pending } =
            &mut self.frames[index].state
            && !region.touched
        {
            *input_started = false;
            *pending = None;
            duplicate = true;
        }
        if duplicate {
            self.ignored(MarkerTag::PromptStart, IgnoreReason::DuplicatePromptStart, out);
            return;
        }

        self.pop_above(index, out);
        let frame = &mut self.frames[index];
        let mut trust = trust;
        match mem::replace(&mut frame.state, ShellState::Finished { generic: None }) {
            ShellState::Prompt { region, .. } => close_region_if_open(region, out),
            ShellState::Executing(command) => {
                // Spec §5.4 rule 4: a command missing `D` closes at the next `A`.
                close_command(
                    command,
                    BlockLifecycle::Interrupted,
                    ExitInfo::Unknown,
                    Trust::Unverified,
                    out,
                );
                // Spec §5.4 rule 3: without `aid` this may just as well be a nested shell's
                // prompt. The innermost reading wins and the boundary is labelled.
                if frame.aid.is_none() && trust == Trust::Verified {
                    trust = Trust::Unverified;
                    out.push(SegAction::Diagnostic(SegDiagnostic::AmbiguousPromptStart));
                }
            }
            ShellState::Finished { generic } => close_region_if_open(generic, out),
        }
        let region = open_region(BlockKind::Prompt, frame.parent, trust, out);
        frame.state =
            ShellState::Prompt { region: Some(region), input_started: false, pending: None };
        frame.boundary_trust = trust;
    }

    /// `A` from a shell not seen before: the first shell of the session, or a shell started
    /// inside the innermost one (spec §5.4 rule 3).
    fn start_shell(&mut self, aid: Option<String>, trust: Trust, out: &mut Vec<SegAction>) {
        if self.alt_screen {
            // A full-screen program is relaying someone's markers. Spec §5.7 and Scenario E:
            // no blocks for intermediate frames.
            self.ignored(MarkerTag::PromptStart, IgnoreReason::AltScreenActive, out);
            return;
        }
        let limit = self.limits.max_nesting_depth.max(1);
        if self.frames.len() >= limit {
            // Bounded nesting: the new shell takes the innermost slot instead of going
            // deeper, so segmentation keeps working at the bound.
            if let Some(frame) = self.frames.pop() {
                close_frame(frame, out);
            }
            out.push(SegAction::Diagnostic(SegDiagnostic::NestingLimitReached { limit }));
        }

        let (parent, cwd) = match self.frames.last_mut() {
            None => {
                close_region_if_open(self.loose.take(), out);
                // The label survives only if the cwd came from this very shell: same `aid`,
                // same channel. Otherwise the attribution is a guess.
                let cwd = self.early_cwd.take().map(|early| Labeled {
                    trust: if early.aid == aid && early.cwd.trust == trust {
                        trust
                    } else {
                        Trust::Unverified
                    },
                    value: early.cwd.value,
                });
                (None, cwd)
            }
            Some(outer) => {
                // The outer shell's region closes: one region is active at a time. If the
                // outer shell gets output again later, a new region opens for it.
                let parent = match &mut outer.state {
                    ShellState::Executing(command) => {
                        close_region_if_open(command.output.take(), out);
                        Some(command.id)
                    }
                    // The outer shell did not announce a command (cmd.exe never does):
                    // there is nothing to nest under, so the new shell's blocks are
                    // siblings of the outer shell's.
                    ShellState::Prompt { region, .. } => {
                        close_region_if_open(region.take(), out);
                        outer.parent
                    }
                    ShellState::Finished { generic } => {
                        close_region_if_open(generic.take(), out);
                        outer.parent
                    }
                };
                (parent, None)
            }
        };

        let region = open_region(BlockKind::Prompt, parent, trust, out);
        self.frames.push(Frame {
            aid,
            channel: trust,
            parent,
            state: ShellState::Prompt { region: Some(region), input_started: false, pending: None },
            boundary_trust: trust,
            cwd,
        });
    }

    /// `B`: the user's input starts. No document change; the prompt block keeps receiving
    /// output (spec §5.5 item 5).
    fn on_input_start(&mut self, aid: Option<&str>, trust: Trust, out: &mut Vec<SegAction>) {
        let Some(index) = self.find(aid, trust) else {
            let reason = self.unattributed(IgnoreReason::NoPrompt);
            self.ignored(MarkerTag::InputStart, reason, out);
            return;
        };
        let reason = match &self.frames[index].state {
            ShellState::Prompt { input_started: false, .. } => None,
            ShellState::Prompt { input_started: true, .. } => {
                Some(IgnoreReason::DuplicateInputStart)
            }
            ShellState::Executing(_) | ShellState::Finished { .. } => Some(IgnoreReason::NoPrompt),
        };
        if let Some(reason) = reason {
            self.ignored(MarkerTag::InputStart, reason, out);
            return;
        }
        self.pop_above(index, out);
        if let ShellState::Prompt { input_started, .. } = &mut self.frames[index].state {
            *input_started = true;
        }
    }

    /// `C`: the prompt ends and a command starts (spec §5.4 states, §5.5 item 1).
    fn on_output_start(&mut self, aid: Option<&str>, trust: Trust, out: &mut Vec<SegAction>) {
        let Some(index) = self.find(aid, trust) else {
            let reason = self.unattributed(IgnoreReason::NoPrompt);
            self.ignored(MarkerTag::OutputStart, reason, out);
            return;
        };
        if !matches!(self.frames[index].state, ShellState::Prompt { .. }) {
            self.ignored(MarkerTag::OutputStart, IgnoreReason::NoPrompt, out);
            return;
        }
        self.pop_above(index, out);
        let frame = &mut self.frames[index];
        let ShellState::Prompt { region, pending, .. } =
            mem::replace(&mut frame.state, ShellState::Finished { generic: None })
        else {
            // Not reachable: the state was checked to be `Prompt` above, and popping inner
            // contexts does not touch this one.
            return;
        };
        close_region_if_open(region, out);

        let id = BlockId::new();
        out.push(SegAction::OpenBlock {
            id,
            kind: BlockKind::Command,
            parent: frame.parent,
            trust,
        });
        // Spec §5.4 rule 6: metadata is set only from what markers carried.
        let mut text_trust = None;
        if let Some(pending) = pending {
            text_trust = Some(pending.trust);
            out.push(SegAction::SetCommandMeta {
                block: id,
                meta: CommandMetaUpdate::Command { text: pending.text, lossy: pending.lossy },
                trust: pending.trust,
            });
        }
        if let Some(cwd) = &frame.cwd {
            out.push(SegAction::SetCommandMeta {
                block: id,
                meta: CommandMetaUpdate::Cwd(cwd.value.clone()),
                trust: cwd.trust,
            });
        }
        let output = open_region(BlockKind::TerminalOutput, Some(id), trust, out);
        frame.state =
            ShellState::Executing(OpenCommand { id, trust, output: Some(output), text_trust });
        frame.boundary_trust = trust;
    }

    /// `D`: the command ends (spec §5.4 states, §5.5 item 3). At a prompt with no command
    /// (a shell that sends no `C`, such as cmd.exe), it ends the prompt block instead.
    fn on_command_end(
        &mut self,
        aid: Option<&str>,
        exit: Option<i32>,
        trust: Trust,
        out: &mut Vec<SegAction>,
    ) {
        let Some(index) = self.find(aid, trust) else {
            let reason = self.unattributed(IgnoreReason::NoCommand);
            self.ignored(MarkerTag::CommandEnd, reason, out);
            return;
        };
        if matches!(self.frames[index].state, ShellState::Finished { .. }) {
            self.ignored(MarkerTag::CommandEnd, IgnoreReason::NoCommand, out);
            return;
        }
        self.pop_above(index, out);
        let frame = &mut self.frames[index];
        match mem::replace(&mut frame.state, ShellState::Finished { generic: None }) {
            ShellState::Executing(command) => {
                let exit = exit.map_or(ExitInfo::Unknown, ExitInfo::Code);
                close_command(command, BlockLifecycle::Finished, exit, trust, out);
            }
            ShellState::Prompt { region, .. } => {
                close_region_if_open(region, out);
                if exit.is_some() {
                    // No command block exists, and none is invented to hold the code.
                    out.push(SegAction::Diagnostic(SegDiagnostic::ExitCodeDropped));
                }
            }
            // Not reachable (checked above); restoring the state keeps this arm harmless.
            finished @ ShellState::Finished { .. } => frame.state = finished,
        }
        frame.boundary_trust = trust;
    }

    /// The shell context a metadata marker describes, with the trust its value gets.
    ///
    /// A marker with an `aid` describes exactly that shell on that channel. A marker
    /// without one (OSC 7 and OSC 9;9 cannot carry it) describes the innermost shell; unless
    /// that shell also has no `aid` and speaks on the same channel, the attribution is a
    /// guess and the value is labelled `Unverified` (spec §5.4 rule 3). So a shell on the
    /// open channel never holds a `Verified` value.
    fn metadata_target(&self, aid: Option<&str>, trust: Trust) -> Option<(usize, Trust)> {
        match aid {
            Some(_) => self.find(aid, trust).map(|index| (index, trust)),
            None => {
                let index = self.frames.len().checked_sub(1)?;
                let frame = &self.frames[index];
                let same_shell = frame.aid.is_none() && frame.channel == trust;
                Some((index, if same_shell { trust } else { Trust::Unverified }))
            }
        }
    }

    /// The command line for the command about to run, or already running (spec §4.6).
    fn on_command_line(
        &mut self,
        aid: Option<&str>,
        raw: &str,
        trust: Trust,
        out: &mut Vec<SegAction>,
    ) {
        let Some((index, trust)) = self.metadata_target(aid, trust) else {
            let reason = self.unattributed(IgnoreReason::NoCommand);
            self.ignored(MarkerTag::CommandLine, reason, out);
            return;
        };
        let clean = sanitize::clean(raw, self.limits.max_payload_bytes);
        if clean.text.is_empty() {
            self.ignored(MarkerTag::CommandLine, IgnoreReason::EmptyPayload, out);
            return;
        }
        let lossy = clean.stripped || clean.truncated;

        let rejected = match &mut self.frames[index].state {
            ShellState::Prompt { pending, .. } => {
                let keeps_verified = trust == Trust::Unverified
                    && pending.as_ref().is_some_and(|old| old.trust == Trust::Verified);
                if keeps_verified {
                    Some(IgnoreReason::WouldReplaceVerified)
                } else {
                    *pending = Some(PendingText { text: clean.text, lossy, trust });
                    None
                }
            }
            ShellState::Executing(command) => {
                let rejected = match (command.text_trust, trust) {
                    // Unset, or a verified value replacing an unverified one. The label
                    // changes together with the value, never on its own.
                    (None, _) | (Some(Trust::Unverified), Trust::Verified) => None,
                    (Some(Trust::Verified), Trust::Unverified) => {
                        Some(IgnoreReason::WouldReplaceVerified)
                    }
                    (Some(_), _) => Some(IgnoreReason::AlreadySet),
                };
                if rejected.is_none() {
                    command.text_trust = Some(trust);
                    out.push(SegAction::SetCommandMeta {
                        block: command.id,
                        meta: CommandMetaUpdate::Command { text: clean.text, lossy },
                        trust,
                    });
                }
                rejected
            }
            ShellState::Finished { .. } => Some(IgnoreReason::NoCommand),
        };
        match rejected {
            Some(reason) => self.ignored(MarkerTag::CommandLine, reason, out),
            None if lossy => out.push(SegAction::Diagnostic(SegDiagnostic::PayloadAltered {
                marker: MarkerTag::CommandLine,
            })),
            None => {}
        }
    }

    /// The shell's working directory. Kept per shell and attached to each command at `C`.
    fn on_cwd(&mut self, aid: Option<String>, raw: &str, trust: Trust, out: &mut Vec<SegAction>) {
        let clean = sanitize::clean(raw, self.limits.max_payload_bytes);
        if clean.truncated {
            // A truncated path is a different path: drop it rather than show it.
            self.ignored(MarkerTag::Cwd, IgnoreReason::PayloadTooLong, out);
            return;
        }
        if clean.text.is_empty() {
            self.ignored(MarkerTag::Cwd, IgnoreReason::EmptyPayload, out);
            return;
        }
        let accepted = match self.metadata_target(aid.as_deref(), trust) {
            Some((index, trust)) => merge_labeled(&mut self.frames[index].cwd, clean.text, trust),
            None if self.frames.is_empty() => {
                // Before the first prompt marker: remember it for the first shell context.
                let keeps_verified = trust == Trust::Unverified
                    && self.early_cwd.as_ref().is_some_and(|old| old.cwd.trust == Trust::Verified);
                if !keeps_verified {
                    self.early_cwd =
                        Some(EarlyCwd { aid, cwd: Labeled { value: clean.text, trust } });
                }
                !keeps_verified
            }
            None => {
                self.ignored(MarkerTag::Cwd, IgnoreReason::UnknownShell, out);
                return;
            }
        };
        if !accepted {
            self.ignored(MarkerTag::Cwd, IgnoreReason::WouldReplaceVerified, out);
        } else if clean.stripped {
            out.push(SegAction::Diagnostic(SegDiagnostic::PayloadAltered {
                marker: MarkerTag::Cwd,
            }));
        }
    }

    // ---- alt screen, clear, idle, end ----------------------------------------------------

    /// Alt-screen enter and leave (spec §5.7). Blocks stay as they are; only routing moves.
    fn on_alt_screen(&mut self, entered: bool, out: &mut Vec<SegAction>) {
        if self.alt_screen == entered {
            out.push(SegAction::Diagnostic(SegDiagnostic::AltScreenToggleIgnored { entered }));
            return;
        }
        self.alt_screen = entered;
        if entered {
            let command = self.frames.last().and_then(|frame| match &frame.state {
                ShellState::Executing(command) => Some(command.id),
                ShellState::Prompt { .. } | ShellState::Finished { .. } => frame.parent,
            });
            out.push(SegAction::EnterAltScreen { command });
        } else {
            out.push(SegAction::LeaveAltScreen);
        }
    }

    /// ED 2 / ED 3 (spec §5.4 "NotIntegrated", §5.5 item 4).
    fn on_clear(&mut self, scrollback: bool, out: &mut Vec<SegAction>) {
        if self.alt_screen {
            // The clear belongs to the alt-screen context's own VT state.
            return;
        }
        let Some(frame) = self.frames.last_mut() else {
            // Not integrated: a full clear starts a new block. History is kept.
            if let Some(region) = self.loose.take() {
                close_region(region, BlockLifecycle::Finished, out);
                out.push(SegAction::ScrollPromptToTop);
            }
            return;
        };
        match &mut frame.state {
            ShellState::Prompt { .. } => out.push(SegAction::ScrollPromptToTop),
            ShellState::Executing(command) => {
                if let Some(region) = &command.output {
                    out.push(SegAction::ClearActiveScreen { block: region.id, scrollback });
                }
            }
            ShellState::Finished { generic } => {
                // Between commands the shell owns the screen, as at the prompt.
                close_region_if_open(generic.take(), out);
                out.push(SegAction::ScrollPromptToTop);
            }
        }
    }

    /// Idle split (spec §5.4 "NotIntegrated": a new block after 30 min idle).
    fn on_idle_timeout(&mut self, out: &mut Vec<SegAction>) {
        if self.frames.is_empty() {
            close_region_if_open(self.loose.take(), out);
        }
    }

    /// The session is over: everything closes, innermost first, and the machine returns to
    /// `NotIntegrated`. Nothing should follow; if output does, it is still routed (into a
    /// new `GenericOutput` block) rather than dropped (spec §5.3: no byte is dropped).
    fn on_session_ended(&mut self, out: &mut Vec<SegAction>) {
        if self.alt_screen {
            self.alt_screen = false;
            out.push(SegAction::LeaveAltScreen);
        }
        while let Some(frame) = self.frames.pop() {
            close_frame(frame, out);
        }
        close_region_if_open(self.loose.take(), out);
        self.early_cwd = None;
    }
}
