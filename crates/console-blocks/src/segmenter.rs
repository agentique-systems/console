//! The segmentation state machine (spec §5.4 "Segmentation states" and rules 1–6, §5.5
//! items 3–5, §5.7; ADR-008, ADR-021).
//!
//! See the crate documentation for the block shapes each shell produces and for the rules
//! that ADR-021 adds to the specification.

use std::fmt;
use std::mem;

use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};

use crate::action::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerTag, SegAction, SegDiagnostic, SegPhase,
    SegState,
};
use crate::input::{MarkerKind, SegInput, SegLimits, ShellMarker};
use crate::sanitize::{self, Controls};

/// The caller's source of block ids (ADR-021 §6).
struct IdSource(Box<dyn FnMut() -> BlockId + Send>);

impl fmt::Debug for IdSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdSource")
    }
}

/// An open terminal region of one shell context.
#[derive(Debug)]
struct Region {
    id: BlockId,
    /// Whether its last output left the cursor away from column 0.
    mid_line: bool,
}

/// A command line received before the command started, waiting for its command block.
#[derive(Debug)]
struct PendingText {
    text: String,
    lossy: bool,
    trust: Trust,
}

/// A running command: its block and its output region.
#[derive(Debug)]
struct OpenCommand {
    id: BlockId,
    output: Region,
    /// Trust of the command text already set on the block, if any.
    text_trust: Option<Trust>,
    /// A full clear happened and nothing was drawn since (ADR-021 §3).
    cleared: bool,
}

/// Where one shell is in its prompt cycle.
#[derive(Debug)]
enum ShellState {
    /// After `A` (and `B` once `input_started`). The prompt block opens with the first
    /// output byte, so a prompt that shows nothing leaves no block (ADR-021 §5).
    Prompt { region: Option<Region>, input_started: bool, pending: Option<PendingText> },
    /// After `C`, or after `B` in a prompt-level shell: the command's output region
    /// receives output.
    Executing(OpenCommand),
    /// After `D`: output goes to a `GenericOutput` block until the next `A`.
    Finished { generic: Option<Region> },
}

impl ShellState {
    fn fresh_prompt() -> Self {
        ShellState::Prompt { region: None, input_started: false, pending: None }
    }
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
    /// Trust of the last boundary marker accepted for this shell; labels regions that open
    /// with their first byte.
    boundary_trust: Trust,
    /// The shell's last reported working directory; attached to each command when it starts.
    cwd: Option<Labeled<String>>,
}

/// A cwd reported on one channel before any shell context of that channel exists.
#[derive(Debug)]
struct EarlyCwd {
    aid: Option<String>,
    path: String,
}

/// The segmentation state machine of spec §5.4.
///
/// Feed it every [`SegInput`] of one session in stream order and apply the [`SegAction`]s it
/// appends, in order, to that session's [`crate::Document`]. It holds no content, reads no
/// clock, and does no I/O; block ids come from the source given to [`Segmenter::new`], so a
/// recorded input sequence replays to the same actions (ADR-021 §6).
///
/// Its memory is bounded by [`SegLimits`]: at most `max_nesting_depth` shell contexts, each
/// with an `aid` of at most `max_aid_bytes` and two payloads of at most `max_payload_bytes`.
///
/// It never fails: unexpected input is ignored with a [`SegDiagnostic`], and output is always
/// routed somewhere visible (spec §5.4 rule 4).
///
/// **Channels (ADR-021 §1).** Shell contexts on the verified channel always sit below those
/// on the open channel, and an open-channel marker only ever sees the latter. So it can
/// open, close, and label unverified blocks, but it cannot close, interrupt, evict, or
/// relabel anything a verified shell created. A verified marker closes the unverified
/// contexts above the shell it belongs to.
#[derive(Debug)]
pub struct Segmenter {
    limits: SegLimits,
    ids: IdSource,
    /// Shell contexts, outermost first: verified ones, then unverified ones. Empty while not
    /// integrated.
    frames: Vec<Frame>,
    /// The open `GenericOutput` block while not integrated.
    loose: Option<Region>,
    alt_screen: bool,
    early_verified_cwd: Option<EarlyCwd>,
    early_unverified_cwd: Option<EarlyCwd>,
}

fn trust_of(verified: bool) -> Trust {
    if verified { Trust::Verified } else { Trust::Unverified }
}

fn open_region(
    ids: &mut IdSource,
    kind: BlockKind,
    parent: Option<BlockId>,
    trust: Trust,
    out: &mut Vec<SegAction>,
) -> Region {
    let id = (ids.0)();
    out.push(SegAction::OpenBlock { id, kind, parent, trust });
    Region { id, mid_line: false }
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
    close_region(command.output, lifecycle, out);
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
    /// Creates a state machine in the `NotIntegrated` state (spec §5.4). `ids` supplies the
    /// id of every block it opens, in order (ADR-021 §6); pass `BlockId::new` for fresh ids
    /// or a recorded sequence for replay.
    #[must_use]
    pub fn new(limits: SegLimits, ids: impl FnMut() -> BlockId + Send + 'static) -> Self {
        Self {
            limits,
            ids: IdSource(Box::new(ids)),
            frames: Vec::new(),
            loose: None,
            alt_screen: false,
            early_verified_cwd: None,
            early_unverified_cwd: None,
        }
    }

    /// The current state: the innermost shell's phase, the alt-screen flag, and the number
    /// of shell contexts (spec §5.4 "Segmentation states").
    #[must_use]
    pub fn state(&self) -> SegState {
        SegState { phase: self.phase(), alt_screen: self.alt_screen, depth: self.frames.len() }
    }

    /// The innermost shell's last reported working directory with its trust label, if it
    /// reported one.
    #[must_use]
    pub fn cwd(&self) -> Option<Labeled<&str>> {
        if let Some(frame) = self.frames.last() {
            let cwd = frame.cwd.as_ref()?;
            return Some(Labeled { value: cwd.value.as_str(), trust: cwd.trust });
        }
        if let Some(early) = &self.early_verified_cwd {
            return Some(Labeled { value: early.path.as_str(), trust: Trust::Verified });
        }
        let early = self.early_unverified_cwd.as_ref()?;
        Some(Labeled { value: early.path.as_str(), trust: Trust::Unverified })
    }

    /// The open region output is routed to: the innermost shell's region, or the open
    /// `GenericOutput` block while not integrated. `None` when that region would first be
    /// opened by the next output (ADR-021 §5). While the alt screen is active, output
    /// bypasses the region (spec §5.7); it is still reported here.
    #[must_use]
    pub fn active_region_id(&self) -> Option<BlockId> {
        let region = match self.frames.last() {
            None => self.loose.as_ref(),
            Some(frame) => match &frame.state {
                ShellState::Prompt { region, .. } => region.as_ref(),
                ShellState::Executing(command) => Some(&command.output),
                ShellState::Finished { generic } => generic.as_ref(),
            },
        };
        region.map(|region| region.id)
    }

    /// Handles one input and appends the resulting actions to `out`, in the order they must
    /// be applied. `out` is not cleared.
    ///
    /// Guarantees (spec §5.3 invariants, §5.4 rules 4 and 6, ADR-021 §1):
    /// - every byte of an [`SegInput::Output`] is routed by exactly one `RouteOutput` or
    ///   `RouteAltScreen` in the same call, to the innermost open region;
    /// - command text and exit codes appear only when a marker carried them;
    /// - an unverified marker never closes or changes a block of a verified shell.
    pub fn handle(&mut self, input: SegInput, out: &mut Vec<SegAction>) {
        match input {
            SegInput::Output { len, cursor_at_line_start, draws } => {
                self.on_output(len, cursor_at_line_start, draws, out);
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

    /// The reason to report for a marker that matches no shell context.
    fn unattributed(&self, when_not_integrated: IgnoreReason) -> IgnoreReason {
        if self.frames.is_empty() { when_not_integrated } else { IgnoreReason::UnknownShell }
    }

    /// The innermost shell context with exactly this `aid` on this channel (spec §5.4
    /// rule 3, ADR-008). A marker never finds a context of the other channel, whatever
    /// `aid` it carries.
    fn find(&self, aid: Option<&str>, channel: Trust) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|frame| frame.channel == channel && frame.aid.as_deref() == aid)
    }

    /// Drops every shell context above `index`: the shell at `index` spoke, so the shells
    /// that ran inside it are gone. Their open blocks close, innermost first.
    ///
    /// Verified contexts sit below unverified ones, so for an unverified shell everything
    /// above it is unverified too (ADR-021 §1).
    fn pop_above(&mut self, index: usize, out: &mut Vec<SegAction>) {
        while self.frames.len() > index + 1 {
            if let Some(frame) = self.frames.pop() {
                close_frame(frame, out);
            }
        }
    }

    // ---- output -------------------------------------------------------------------------

    fn on_output(
        &mut self,
        len: usize,
        cursor_at_line_start: bool,
        draws: bool,
        out: &mut Vec<SegAction>,
    ) {
        if len == 0 {
            return;
        }
        if self.alt_screen {
            // Spec §5.7: intermediate frames belong to the session's alt-screen context.
            out.push(SegAction::RouteAltScreen { len });
            return;
        }
        if draws {
            // Whoever draws, the clear is no longer the last thing on the screen. That holds
            // for every running command, not only the innermost: a nested shell that draws
            // after an outer command's clear undoes it too (ADR-021 §3, amendment).
            for frame in &mut self.frames {
                if let ShellState::Executing(command) = &mut frame.state {
                    command.cleared = false;
                }
            }
        }
        let region = self.active_region(out);
        region.mid_line = !cursor_at_line_start;
        let block = region.id;
        out.push(SegAction::RouteOutput { block, len });
    }

    /// The innermost shell's region, opened first if it has none yet (spec §5.4 states,
    /// §5.5 item 5). Regions of outer shells stay open underneath and receive nothing while
    /// an inner shell context exists.
    fn active_region(&mut self, out: &mut Vec<SegAction>) -> &mut Region {
        let ids = &mut self.ids;
        let Some(frame) = self.frames.last_mut() else {
            // Not integrated: no boundary was ever verified.
            return self.loose.get_or_insert_with(|| {
                open_region(ids, BlockKind::GenericOutput, None, Trust::Unverified, out)
            });
        };
        let (parent, trust) = (frame.parent, frame.boundary_trust);
        match &mut frame.state {
            ShellState::Prompt { region, .. } => region
                .get_or_insert_with(|| open_region(ids, BlockKind::Prompt, parent, trust, out)),
            ShellState::Executing(command) => &mut command.output,
            ShellState::Finished { generic } => generic.get_or_insert_with(|| {
                open_region(ids, BlockKind::GenericOutput, parent, trust, out)
            }),
        }
    }

    // ---- markers ------------------------------------------------------------------------

    fn on_marker(&mut self, marker: ShellMarker, out: &mut Vec<SegAction>) {
        let ShellMarker { kind, aid, verified } = marker;
        let aid = aid.filter(|aid| !aid.is_empty());
        let trust = trust_of(verified);
        let tag = match &kind {
            MarkerKind::PromptStart => MarkerTag::PromptStart,
            MarkerKind::InputStart { .. } => MarkerTag::InputStart,
            MarkerKind::OutputStart => MarkerTag::OutputStart,
            MarkerKind::CommandEnd { .. } => MarkerTag::CommandEnd,
            MarkerKind::CommandLine { .. } => MarkerTag::CommandLine,
            MarkerKind::Cwd(_) => MarkerTag::Cwd,
        };
        if aid.as_ref().is_some_and(|aid| aid.len() > self.limits.max_aid_bytes) {
            self.ignored(tag, IgnoreReason::AidTooLong, out);
            return;
        }
        match kind {
            MarkerKind::PromptStart => self.on_prompt_start(aid, trust, out),
            MarkerKind::InputStart { prompt_level } => {
                self.on_input_start(aid.as_deref(), trust, prompt_level, out);
            }
            MarkerKind::OutputStart => self.on_output_start(aid.as_deref(), trust, out),
            MarkerKind::CommandEnd { exit } => {
                self.on_command_end(aid.as_deref(), exit, trust, out);
            }
            MarkerKind::CommandLine { text, truncated } => {
                self.on_command_line(aid.as_deref(), &text, truncated, trust, out);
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
        let closed_inner_shells = self.frames.len() > index + 1;
        self.pop_above(index, out);
        let frame = &mut self.frames[index];
        let mut label = Some(trust);
        match mem::replace(&mut frame.state, ShellState::fresh_prompt()) {
            // The next prompt always starts a new block (spec §5.5 item 3).
            ShellState::Prompt { region: Some(region), .. } => {
                close_region(region, BlockLifecycle::Finished, out);
            }
            // `A` again before the prompt showed anything: the prompt simply restarts. Its
            // label stays as it was.
            ShellState::Prompt { region: None, .. } => label = None,
            ShellState::Executing(command) => {
                // Spec §5.4 rule 4: a command missing `D` closes at the next `A`.
                let cleared = command.cleared;
                close_command(
                    command,
                    BlockLifecycle::Interrupted,
                    ExitInfo::Unknown,
                    Trust::Unverified,
                    out,
                );
                if cleared {
                    out.push(SegAction::ScrollPromptToTop);
                }
                // Spec §5.4 rule 3: without `aid` this may just as well be a nested shell's
                // prompt. The innermost reading wins and the boundary is labelled.
                if frame.aid.is_none() && trust == Trust::Verified {
                    label = Some(Trust::Unverified);
                    out.push(SegAction::Diagnostic(SegDiagnostic::AmbiguousPromptStart));
                }
            }
            ShellState::Finished { generic } => close_region_if_open(generic, out),
        }
        match label {
            Some(label) => frame.boundary_trust = label,
            // Only a marker that changed nothing is reported as ignored.
            None if closed_inner_shells => {}
            None => {
                self.ignored(MarkerTag::PromptStart, IgnoreReason::DuplicatePromptStart, out);
            }
        }
    }

    /// `A` from a shell not seen before on its channel: the first shell of the session, or
    /// a shell started inside the innermost one (spec §5.4 rule 3).
    fn start_shell(&mut self, aid: Option<String>, channel: Trust, out: &mut Vec<SegAction>) {
        if self.alt_screen {
            // A full-screen program is relaying someone's markers. Spec §5.7 and Scenario E:
            // no blocks for intermediate frames.
            self.ignored(MarkerTag::PromptStart, IgnoreReason::AltScreenActive, out);
            return;
        }
        let limit = self.limits.max_nesting_depth.max(1);
        match channel {
            Trust::Verified => {
                // A verified shell goes below every unverified context: those close, so
                // that nothing unverified can ever sit between verified shells or take a
                // slot a verified shell needs (ADR-021 §1).
                while self.frames.last().is_some_and(|top| top.channel == Trust::Unverified) {
                    if let Some(frame) = self.frames.pop() {
                        close_frame(frame, out);
                    }
                }
                if self.frames.len() >= limit {
                    if let Some(frame) = self.frames.pop() {
                        close_frame(frame, out);
                    }
                    out.push(SegAction::Diagnostic(SegDiagnostic::NestingLimitReached { limit }));
                }
            }
            Trust::Unverified => {
                if self.frames.len() >= limit {
                    // Bounded nesting: the new shell takes the innermost slot instead of
                    // going deeper, but never a verified shell's slot (ADR-021 §1).
                    if self.frames.last().is_some_and(|top| top.channel == Trust::Verified) {
                        self.ignored(MarkerTag::PromptStart, IgnoreReason::NestingLimit, out);
                        return;
                    }
                    if let Some(frame) = self.frames.pop() {
                        close_frame(frame, out);
                    }
                    out.push(SegAction::Diagnostic(SegDiagnostic::NestingLimitReached { limit }));
                }
            }
        }

        let (parent, cwd) = match self.frames.last() {
            None => {
                close_region_if_open(self.loose.take(), out);
                // The first shell of its channel takes over a cwd that channel reported
                // early. The label survives only if the `aid` says it is the same shell.
                let early = match channel {
                    Trust::Verified => self.early_verified_cwd.take(),
                    Trust::Unverified => self.early_unverified_cwd.take(),
                };
                let cwd = early.map(|early| Labeled {
                    trust: if early.aid == aid { channel } else { Trust::Unverified },
                    value: early.path,
                });
                (None, cwd)
            }
            // The outer shell's region stays open underneath; it receives nothing while
            // this context exists. During a command the new shell nests under it; at a
            // prompt there is nothing to nest under, so its blocks are siblings.
            Some(outer) => {
                let parent = match &outer.state {
                    ShellState::Executing(command) => Some(command.id),
                    ShellState::Prompt { .. } | ShellState::Finished { .. } => outer.parent,
                };
                (parent, None)
            }
        };

        self.frames.push(Frame {
            aid,
            channel,
            parent,
            state: ShellState::fresh_prompt(),
            boundary_trust: channel,
            cwd,
        });
        // The order every channel rule rests on: verified contexts first (ADR-021 §1).
        debug_assert!(
            self.frames.is_sorted_by_key(|frame| frame.channel == Trust::Unverified),
            "verified shell contexts must sit below unverified ones"
        );
    }

    /// `B`: the user's input starts. For a prompt-level shell it also starts the command
    /// (ADR-021 §2); otherwise the document does not change and the prompt block keeps
    /// receiving output (spec §5.5 item 5).
    fn on_input_start(
        &mut self,
        aid: Option<&str>,
        trust: Trust,
        prompt_level: bool,
        out: &mut Vec<SegAction>,
    ) {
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
        if prompt_level {
            self.start_command(index, trust, out);
        } else if let ShellState::Prompt { input_started, .. } = &mut self.frames[index].state {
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
        self.start_command(index, trust, out);
    }

    /// Closes the prompt of the shell at `index` and opens its command block with a fresh
    /// output region (spec §5.5 item 1). Does nothing unless that shell is at a prompt.
    fn start_command(&mut self, index: usize, trust: Trust, out: &mut Vec<SegAction>) {
        let frame = &mut self.frames[index];
        let (region, pending) =
            match mem::replace(&mut frame.state, ShellState::Finished { generic: None }) {
                ShellState::Prompt { region, pending, .. } => (region, pending),
                // Callers check for a prompt first; restoring keeps this arm harmless.
                other => {
                    frame.state = other;
                    return;
                }
            };
        close_region_if_open(region, out);

        let id = (self.ids.0)();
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
        let output = open_region(&mut self.ids, BlockKind::TerminalOutput, Some(id), trust, out);
        frame.state = ShellState::Executing(OpenCommand { id, output, text_trust, cleared: false });
        frame.boundary_trust = trust;
    }

    /// `D`: the command ends (spec §5.4 states, §5.5 item 3). At a prompt with no command
    /// (an empty line, or a shell that announced no command) it ends the prompt block.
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
                let cleared = command.cleared;
                let exit = exit.map_or(ExitInfo::Unknown, ExitInfo::Code);
                close_command(command, BlockLifecycle::Finished, exit, trust, out);
                if cleared {
                    // `clear` typed as a command: a clear at the prompt after all, so the
                    // next prompt starts at the top (ADR-021 §3, Scenario M).
                    out.push(SegAction::ScrollPromptToTop);
                }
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
    /// without one (OSC 7 and OSC 9;9 cannot carry it) describes the innermost shell of its
    /// own channel; if that shell has an `aid`, the attribution is a guess and the value is
    /// labelled `Unverified` (spec §5.4 rule 3). Metadata never crosses channels: an
    /// open-channel marker cannot label a verified shell's blocks (ADR-021 §1).
    fn metadata_target(&self, aid: Option<&str>, channel: Trust) -> Option<(usize, Trust)> {
        match aid {
            Some(_) => self.find(aid, channel).map(|index| (index, channel)),
            None => {
                let index = self.frames.iter().rposition(|frame| frame.channel == channel)?;
                let same_shell = self.frames[index].aid.is_none();
                Some((index, if same_shell { channel } else { Trust::Unverified }))
            }
        }
    }

    /// The command line for the command about to run, or already running (spec §4.6).
    fn on_command_line(
        &mut self,
        aid: Option<&str>,
        raw: &str,
        truncated: bool,
        trust: Trust,
        out: &mut Vec<SegAction>,
    ) {
        let Some((index, trust)) = self.metadata_target(aid, trust) else {
            let reason = self.unattributed(IgnoreReason::NoCommand);
            self.ignored(MarkerTag::CommandLine, reason, out);
            return;
        };
        let clean =
            sanitize::clean(raw, self.limits.max_payload_bytes, Controls::KeepLineFeedAndTab);
        if clean.text.is_empty() {
            self.ignored(MarkerTag::CommandLine, IgnoreReason::EmptyPayload, out);
            return;
        }
        let altered = clean.stripped || clean.truncated;
        let lossy = altered || truncated;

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
            None if altered => out.push(SegAction::Diagnostic(SegDiagnostic::PayloadAltered {
                marker: MarkerTag::CommandLine,
            })),
            None => {}
        }
    }

    /// The shell's working directory. Kept per shell and attached to each command when it
    /// starts.
    fn on_cwd(&mut self, aid: Option<String>, raw: &str, trust: Trust, out: &mut Vec<SegAction>) {
        let clean = sanitize::clean(raw, self.limits.max_payload_bytes, Controls::StripAll);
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
            // Before the first prompt marker of this channel: remember it for that
            // channel's first shell. An open-channel cwd is only remembered while no shell
            // is known at all, so that it cannot be pinned on some later, unrelated shell.
            // (Verified contexts come first, so "no verified shell" is a look at the
            // outermost context.)
            None if trust == Trust::Verified
                && self.frames.first().is_none_or(|f| f.channel == Trust::Unverified) =>
            {
                self.early_verified_cwd = Some(EarlyCwd { aid, path: clean.text });
                true
            }
            None if self.frames.is_empty() => {
                self.early_unverified_cwd = Some(EarlyCwd { aid, path: clean.text });
                true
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

    /// ED 2 / ED 3 (spec §5.4 "NotIntegrated", §5.5 item 4, ADR-021 §3).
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
                // Whether this was `clear` or a redraw shows when the command ends.
                command.cleared = true;
                out.push(SegAction::ClearActiveScreen { block: command.output.id, scrollback });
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
        self.early_verified_cwd = None;
        self.early_unverified_cwd = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The region the last `RouteOutput` named, if any.
    fn routed(actions: &[SegAction]) -> Option<BlockId> {
        actions.iter().rev().find_map(|action| match action {
            SegAction::RouteOutput { block, .. } => Some(*block),
            _ => None,
        })
    }

    #[test]
    fn active_region_is_where_the_next_output_goes_if_that_region_is_open() {
        let mut segmenter = Segmenter::new(SegLimits::default(), BlockId::new);
        let mut actions = Vec::new();
        let output = SegInput::Output { len: 1, cursor_at_line_start: false, draws: true };
        let marker = |kind, aid: &str| SegInput::Marker(ShellMarker::new(kind, true).with_aid(aid));

        // Not integrated: the block opens with its first byte.
        assert_eq!(segmenter.active_region_id(), None);
        segmenter.handle(output.clone(), &mut actions);
        let loose = routed(&actions);
        assert!(loose.is_some());
        assert_eq!(segmenter.active_region_id(), loose);

        // A prompt has no region until it shows something.
        segmenter.handle(marker(MarkerKind::PromptStart, "1"), &mut actions);
        assert_eq!(segmenter.active_region_id(), None);
        actions.clear();
        segmenter.handle(output.clone(), &mut actions);
        let prompt = routed(&actions);
        assert_eq!(segmenter.active_region_id(), prompt);

        // A command's output region opens with the command.
        actions.clear();
        segmenter.handle(marker(MarkerKind::OutputStart, "1"), &mut actions);
        let command_output = actions.iter().find_map(|action| match action {
            SegAction::OpenBlock { id, kind: BlockKind::TerminalOutput, .. } => Some(*id),
            _ => None,
        });
        assert!(command_output.is_some());
        assert_eq!(segmenter.active_region_id(), command_output);

        // A nested shell takes over without a region of its own; the outer one stays open.
        segmenter.handle(marker(MarkerKind::PromptStart, "2"), &mut actions);
        assert_eq!(segmenter.active_region_id(), None);
        actions.clear();
        segmenter.handle(output.clone(), &mut actions);
        assert_eq!(segmenter.active_region_id(), routed(&actions));
        assert_ne!(segmenter.active_region_id(), command_output);

        // The alt screen bypasses the region and does not change it.
        let inner = segmenter.active_region_id();
        segmenter.handle(SegInput::AltScreen { entered: true }, &mut actions);
        assert_eq!(segmenter.active_region_id(), inner);
        segmenter.handle(SegInput::AltScreen { entered: false }, &mut actions);
        assert_eq!(segmenter.active_region_id(), inner);

        // After the command there is nothing open until output arrives.
        segmenter.handle(marker(MarkerKind::CommandEnd { exit: None }, "1"), &mut actions);
        assert_eq!(segmenter.active_region_id(), None);
        segmenter.handle(SegInput::SessionEnded, &mut actions);
        assert_eq!(segmenter.active_region_id(), None);
    }
}
