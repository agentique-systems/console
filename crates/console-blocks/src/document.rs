//! The in-memory block document (spec §5.1, §5.2) that segmentation actions build.
//!
//! The document holds structure and metadata only: ids, envelopes, command metadata, and
//! byte counts per block. Content bytes live in VT state and in historical storage
//! (spec §5.6), which are other crates' business. Retention policy is too; the document
//! offers [`Document::evict`] for it (ADR-021 §5).

use std::collections::{HashMap, HashSet};

use console_domain::{
    BlockEnvelope, BlockId, BlockKind, BlockLifecycle, CommandMeta, CommandStatus, ContentOrigin,
    DocumentId, EnvPath, ExitInfo, TerminalSessionId, Timestamp, Trust,
};

use crate::action::{CommandMetaUpdate, Labeled, SegAction};

/// Schema version of the payloads this crate produces (spec §5.2 `schema_version`).
const SCHEMA_VERSION: u32 = 1;

/// Execution metadata of a `Command` block, each value with the trust of the marker that
/// supplied it (spec §4.6, §5.4 rules 2 and 6; ADR-021 §7).
///
/// Every optional field is `None` until a marker supplies it; nothing is inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRecord {
    /// The command line, if a marker carried one.
    pub command: Option<Labeled<String>>,
    /// `true` when `command` is not the whole command: control characters were removed, or
    /// it was truncated here or by the sender (spec §5.4 rule 5, ADR-008).
    pub command_lossy: bool,
    /// The shell's working directory when the command started, as text in the session's
    /// environment, if the shell reported one.
    pub cwd: Option<Labeled<String>>,
    /// How the command ended; `None` while it runs. A code is present only if `D` carried
    /// one.
    pub exit: Option<Labeled<ExitInfo>>,
    /// When the command block opened.
    pub started_at: Timestamp,
    /// When the command block closed.
    pub ended_at: Option<Timestamp>,
}

impl CommandRecord {
    /// The status to display (spec §4.6).
    #[must_use]
    pub fn status(&self, lifecycle: BlockLifecycle) -> CommandStatus {
        let meta = CommandMeta { exit: self.exit.map(|exit| exit.value), ..Default::default() };
        meta.status(lifecycle)
    }

    /// The domain form of this record, without trust labels. The caller supplies `cwd`
    /// because only it knows the session's execution environment (spec §11.3: paths are
    /// environment-tagged).
    #[must_use]
    pub fn to_meta(&self, cwd: Option<EnvPath>) -> CommandMeta {
        CommandMeta {
            command: self.command.as_ref().map(|command| command.value.clone()),
            cwd,
            started_at: Some(self.started_at),
            ended_at: self.ended_at,
            exit: self.exit.map(|exit| exit.value),
        }
    }
}

/// One block of a [`Document`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockEntry {
    /// The block's envelope (spec §5.2).
    pub envelope: BlockEnvelope,
    /// Command metadata; `Some` exactly for `Command` blocks.
    pub command: Option<CommandRecord>,
    /// Number of output bytes routed to this block. Always 0 for `Command` blocks.
    pub output_bytes: u64,
    /// The block closed with the cursor away from column 0 (spec §5.5 item 3).
    pub ends_without_newline: bool,
    /// Number of child blocks that are still open.
    open_children: u32,
}

/// The session's alt-screen context while it is active (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltScreen {
    /// The command that was running when the alt screen was entered, if known and still in
    /// the document.
    pub command: Option<BlockId>,
}

/// Why an action could not be applied, or what [`Document::validate`] found.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DocumentError {
    /// A block with this id already exists.
    #[error("block {0} already exists")]
    DuplicateBlock(BlockId),
    /// No block has this id.
    #[error("block {0} does not exist")]
    UnknownBlock(BlockId),
    /// The block is closed and can no longer change (spec §5.3).
    #[error("block {0} is closed")]
    BlockClosed(BlockId),
    /// The block is still open, so it cannot be evicted.
    #[error("block {0} is still open")]
    BlockOpen(BlockId),
    /// The parent does not exist, is closed, or is not a `Command` block.
    #[error("block {block} cannot be opened under parent {parent}")]
    InvalidParent {
        /// The block being opened.
        block: BlockId,
        /// The parent it named.
        parent: BlockId,
    },
    /// A `TerminalOutput` block needs a parent command (spec §5.2).
    #[error("terminal output block {0} has no parent command")]
    MissingParent(BlockId),
    /// Output was routed to a region that is open but not the innermost one: only one
    /// region is active for routing at any time (spec §5.3).
    #[error("output for region {requested}, but the innermost open region is {innermost}")]
    NotInnermostRegion {
        /// The region that receives output now.
        innermost: BlockId,
        /// The region that was named.
        requested: BlockId,
    },
    /// The block is not a terminal region (`Prompt`, `TerminalOutput`, `GenericOutput`).
    #[error("block {0} is not a terminal region")]
    NotATerminalRegion(BlockId),
    /// The block is not a `Command` block.
    #[error("block {0} is not a command")]
    NotACommand(BlockId),
    /// The block still has open children.
    #[error("block {0} still has open children")]
    OpenChildren(BlockId),
    /// `CloseBlock` named `Active` as the closing lifecycle.
    #[error("block {0} cannot be closed as active")]
    NotAClosingLifecycle(BlockId),
    /// An unverified value would replace a verified one (spec §5.4 rule 2).
    #[error("unverified metadata cannot replace verified metadata on block {0}")]
    WouldReplaceVerified(BlockId),
    /// The alt screen is already active.
    #[error("the alt screen is already active")]
    AltScreenAlreadyActive,
    /// The alt screen is not active.
    #[error("the alt screen is not active")]
    AltScreenNotActive,
    /// [`Document::validate`] found a broken invariant.
    #[error("document invariant broken: {what}")]
    Invalid {
        /// The block where it was found, if it concerns one block.
        block: Option<BlockId>,
        /// Which invariant.
        what: &'static str,
    },
}

/// A surface's content document for one terminal session: an ordered sequence of typed
/// blocks (spec §5.1), built by applying [`SegAction`]s.
///
/// Blocks are kept in the order they were opened, so a parent always precedes its children.
/// The document enforces the structural invariants of spec §5.3: lifecycles only move
/// forward, a closed block never changes, and exactly one region is active for routing: the
/// innermost open one. Regions of outer shells may stay open underneath while an inner
/// shell's blocks receive the output.
#[derive(Debug, Clone)]
pub struct Document {
    id: DocumentId,
    session: TerminalSessionId,
    blocks: Vec<BlockEntry>,
    index: HashMap<BlockId, usize>,
    /// The open terminal regions in the order they were opened; the last one receives
    /// output. Never longer than the segmenter's nesting bound.
    open_regions: Vec<BlockId>,
    alt_screen: Option<AltScreen>,
    alt_screen_bytes: u64,
}

impl Document {
    /// Creates an empty document whose blocks originate from `session`.
    #[must_use]
    pub fn new(id: DocumentId, session: TerminalSessionId) -> Self {
        Self {
            id,
            session,
            blocks: Vec::new(),
            index: HashMap::new(),
            open_regions: Vec::new(),
            alt_screen: None,
            alt_screen_bytes: 0,
        }
    }

    /// The document's identity.
    #[must_use]
    pub fn id(&self) -> DocumentId {
        self.id
    }

    /// The blocks in document order (the order they were opened).
    pub fn blocks(&self) -> impl DoubleEndedIterator<Item = &BlockEntry> + ExactSizeIterator {
        self.blocks.iter()
    }

    /// Number of blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// True when the document has no blocks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Looks a block up by id.
    #[must_use]
    pub fn get(&self, id: BlockId) -> Option<&BlockEntry> {
        self.index.get(&id).map(|&position| &self.blocks[position])
    }

    /// The innermost open terminal region: the only one output can be routed to
    /// (spec §5.3).
    #[must_use]
    pub fn innermost_region(&self) -> Option<&BlockEntry> {
        self.open_regions.last().and_then(|id| self.get(*id))
    }

    /// Number of terminal regions that are open (the innermost one plus those of outer
    /// shells underneath).
    #[must_use]
    pub fn open_region_count(&self) -> usize {
        self.open_regions.len()
    }

    /// The alt-screen context, while it is active (spec §5.7).
    #[must_use]
    pub fn alt_screen(&self) -> Option<AltScreen> {
        self.alt_screen
    }

    /// Total bytes routed to the alt-screen context instead of a block.
    #[must_use]
    pub fn alt_screen_bytes(&self) -> u64 {
        self.alt_screen_bytes
    }

    /// Applies one action. `now` stamps the blocks it changes.
    ///
    /// On error the document is unchanged. The actions of a [`crate::Segmenter`] fed with
    /// one session's inputs always apply cleanly to that session's document; an error
    /// means actions were lost, reordered, or applied to the wrong document.
    pub fn apply(&mut self, action: &SegAction, now: Timestamp) -> Result<(), DocumentError> {
        match action {
            SegAction::OpenBlock { id, kind, parent, trust } => {
                self.open(*id, *kind, *parent, *trust, now)
            }
            SegAction::RouteOutput { block, len } => self.route(*block, *len, now),
            SegAction::RouteAltScreen { len } => {
                if self.alt_screen.is_none() {
                    return Err(DocumentError::AltScreenNotActive);
                }
                self.alt_screen_bytes = self.alt_screen_bytes.saturating_add(to_u64(*len));
                Ok(())
            }
            SegAction::CloseBlock { id, lifecycle, ends_without_newline } => {
                self.close(*id, *lifecycle, *ends_without_newline, now)
            }
            SegAction::SetCommandMeta { block, meta, trust } => {
                self.set_meta(*block, meta, *trust, now)
            }
            SegAction::EnterAltScreen { command } => {
                if self.alt_screen.is_some() {
                    return Err(DocumentError::AltScreenAlreadyActive);
                }
                if let Some(command) = *command {
                    let position = self.position(command)?;
                    if self.blocks[position].envelope.kind != BlockKind::Command {
                        return Err(DocumentError::NotACommand(command));
                    }
                }
                self.alt_screen = Some(AltScreen { command: *command });
                Ok(())
            }
            SegAction::LeaveAltScreen => {
                if self.alt_screen.take().is_none() {
                    return Err(DocumentError::AltScreenNotActive);
                }
                Ok(())
            }
            SegAction::ClearActiveScreen { block, .. } => {
                // The VT instance clears; the document records that the block changed.
                let position = self.open_region(*block)?;
                touch(&mut self.blocks[position], now);
                Ok(())
            }
            // A view hint and a log note: the document itself does not change.
            SegAction::ScrollPromptToTop | SegAction::Diagnostic(_) => Ok(()),
        }
    }

    /// Removes a closed block and its descendants from the document and returns them in
    /// document order, for retention policies (spec §5.6 budgets, ADR-021 §5).
    ///
    /// Only closed blocks can go: an open block is still part of the live session. A closed
    /// block's descendants are closed too, so no parent link is left dangling. Costs O(n)
    /// in the number of blocks.
    pub fn evict(&mut self, id: BlockId) -> Result<Vec<BlockEntry>, DocumentError> {
        let position = self.position(id)?;
        if !self.blocks[position].envelope.lifecycle.is_closed() {
            return Err(DocumentError::BlockOpen(id));
        }
        // A parent precedes its children, so one forward pass finds every descendant.
        let mut doomed = HashSet::from([id]);
        for entry in &self.blocks[position + 1..] {
            if entry.envelope.parent.is_some_and(|parent| doomed.contains(&parent)) {
                doomed.insert(entry.envelope.id);
            }
        }
        let (evicted, kept): (Vec<BlockEntry>, Vec<BlockEntry>) = std::mem::take(&mut self.blocks)
            .into_iter()
            .partition(|entry| doomed.contains(&entry.envelope.id));
        self.blocks = kept;
        self.index = self
            .blocks
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.envelope.id, position))
            .collect();
        if let Some(alt_screen) = &mut self.alt_screen
            && alt_screen.command.is_some_and(|command| doomed.contains(&command))
        {
            alt_screen.command = None;
        }
        Ok(evicted)
    }

    /// Withdraws verification from the whole document: every block labelled
    /// [`Trust::Verified`] becomes `Unverified`, closed blocks included, and so does every
    /// verified field of every command record (ADR-021, amendment "losing verification
    /// withdraws it from the whole session"). This is the one change a closed block can
    /// undergo. Nothing else changes: content, command text, exit codes, lifecycles, and
    /// also the blocks' revisions, because the change is reported once for the whole
    /// document (protocol `DocumentOp.verification_lost`) and not once per block; whoever
    /// caches by `(id, revision)` drops the labels on that report.
    ///
    /// Returns the number of blocks that changed; a second call changes nothing and returns
    /// 0. Costs O(blocks).
    pub fn revoke_verification(&mut self) -> usize {
        let mut changed = 0;
        for entry in &mut self.blocks {
            let (text, cwd, exit) = match &mut entry.command {
                Some(command) => (
                    command.command.as_mut().map(|text| &mut text.trust),
                    command.cwd.as_mut().map(|cwd| &mut cwd.trust),
                    command.exit.as_mut().map(|exit| &mut exit.trust),
                ),
                None => (None, None, None),
            };
            let mut relabelled = false;
            for label in [Some(&mut entry.envelope.trust), text, cwd, exit].into_iter().flatten() {
                if *label == Trust::Verified {
                    *label = Trust::Unverified;
                    relabelled = true;
                }
            }
            changed += usize::from(relabelled);
        }
        changed
    }

    /// Checks every structural invariant from scratch (spec §5.2, §5.3):
    /// ids are unique; parents exist, precede their children, and are commands; no open
    /// block sits under a closed parent; the open regions are tracked in opening order;
    /// command metadata exists exactly on command blocks.
    pub fn validate(&self) -> Result<(), DocumentError> {
        let invalid = |block: Option<BlockId>, what: &'static str| {
            Err(DocumentError::Invalid { block, what })
        };
        if self.index.len() != self.blocks.len() {
            return invalid(None, "block ids are not unique");
        }
        let mut open_children = vec![0u32; self.blocks.len()];
        let mut open_regions = Vec::new();
        for (position, entry) in self.blocks.iter().enumerate() {
            let envelope = &entry.envelope;
            let id = Some(envelope.id);
            if self.index.get(&envelope.id) != Some(&position) {
                return invalid(id, "index does not point at the block");
            }
            if envelope.document_id != self.id {
                return invalid(id, "block belongs to another document");
            }
            let is_command = envelope.kind == BlockKind::Command;
            if entry.command.is_some() != is_command {
                return invalid(id, "command metadata must exist exactly on command blocks");
            }
            if is_command && entry.output_bytes != 0 {
                return invalid(id, "a command block holds no bytes itself");
            }
            let open = !envelope.lifecycle.is_closed();
            if open && entry.ends_without_newline {
                return invalid(id, "only a closed block can end without a newline");
            }
            if let Some(command) = &entry.command
                && open == command.ended_at.is_some()
            {
                return invalid(id, "a command has an end time exactly when it is closed");
            }
            match envelope.parent {
                None if envelope.kind == BlockKind::TerminalOutput => {
                    return invalid(id, "terminal output without a parent command");
                }
                None => {}
                Some(parent) => {
                    let Some(&parent_position) = self.index.get(&parent) else {
                        return invalid(id, "parent does not exist");
                    };
                    if parent_position >= position {
                        return invalid(id, "parent does not precede its child");
                    }
                    let parent_envelope = &self.blocks[parent_position].envelope;
                    if parent_envelope.kind != BlockKind::Command {
                        return invalid(id, "parent is not a command");
                    }
                    if open {
                        if parent_envelope.lifecycle.is_closed() {
                            return invalid(id, "open block under a closed parent");
                        }
                        open_children[parent_position] += 1;
                    }
                }
            }
            if open && envelope.kind.is_terminal_region() {
                open_regions.push(envelope.id);
            }
        }
        if open_regions != self.open_regions {
            return invalid(None, "open regions are not tracked in opening order");
        }
        for (entry, expected) in self.blocks.iter().zip(open_children) {
            if entry.open_children != expected {
                return invalid(Some(entry.envelope.id), "open-children count is wrong");
            }
        }
        if let Some(AltScreen { command: Some(command) }) = self.alt_screen {
            let is_command =
                self.get(command).is_some_and(|entry| entry.envelope.kind == BlockKind::Command);
            if !is_command {
                return invalid(Some(command), "alt-screen command is not a command block");
            }
        }
        Ok(())
    }

    /// The position of block `id` in document order among the blocks the document holds
    /// (0 is the first), or `None` if it does not hold the block. Constant time. Positions of
    /// later blocks shift when earlier blocks are evicted, so a caller must not keep them
    /// across an eviction (spec §5.6; used by the document publisher for window tests).
    #[must_use]
    pub fn position_of(&self, id: BlockId) -> Option<usize> {
        self.index.get(&id).copied()
    }

    fn position(&self, id: BlockId) -> Result<usize, DocumentError> {
        self.position_of(id).ok_or(DocumentError::UnknownBlock(id))
    }

    /// The position of `id`, provided it is an open terminal region.
    fn open_region(&self, id: BlockId) -> Result<usize, DocumentError> {
        let position = self.position(id)?;
        let envelope = &self.blocks[position].envelope;
        if !envelope.kind.is_terminal_region() {
            return Err(DocumentError::NotATerminalRegion(id));
        }
        if envelope.lifecycle.is_closed() {
            return Err(DocumentError::BlockClosed(id));
        }
        Ok(position)
    }

    fn open(
        &mut self,
        id: BlockId,
        kind: BlockKind,
        parent: Option<BlockId>,
        trust: Trust,
        now: Timestamp,
    ) -> Result<(), DocumentError> {
        if self.index.contains_key(&id) {
            return Err(DocumentError::DuplicateBlock(id));
        }
        let parent_position = match parent {
            None if kind == BlockKind::TerminalOutput => {
                return Err(DocumentError::MissingParent(id));
            }
            None => None,
            Some(parent) => {
                let usable = self.index.get(&parent).copied().filter(|&position| {
                    let envelope = &self.blocks[position].envelope;
                    envelope.kind == BlockKind::Command && !envelope.lifecycle.is_closed()
                });
                match usable {
                    Some(position) => Some(position),
                    None => return Err(DocumentError::InvalidParent { block: id, parent }),
                }
            }
        };

        let position = self.blocks.len();
        self.blocks.push(BlockEntry {
            envelope: BlockEnvelope {
                id,
                document_id: self.id,
                parent,
                kind,
                schema_version: SCHEMA_VERSION,
                origin: ContentOrigin::Shell { session: self.session },
                trust,
                lifecycle: BlockLifecycle::Active,
                created_at: now,
                updated_at: now,
                revision: 0,
            },
            command: (kind == BlockKind::Command).then_some(CommandRecord {
                command: None,
                command_lossy: false,
                cwd: None,
                exit: None,
                started_at: now,
                ended_at: None,
            }),
            output_bytes: 0,
            ends_without_newline: false,
            open_children: 0,
        });
        self.index.insert(id, position);
        if let Some(parent_position) = parent_position {
            self.blocks[parent_position].open_children += 1;
        }
        if kind.is_terminal_region() {
            self.open_regions.push(id);
        }
        Ok(())
    }

    fn route(&mut self, id: BlockId, len: usize, now: Timestamp) -> Result<(), DocumentError> {
        let position = self.open_region(id)?;
        if let Some(&innermost) = self.open_regions.last()
            && innermost != id
        {
            return Err(DocumentError::NotInnermostRegion { innermost, requested: id });
        }
        let entry = &mut self.blocks[position];
        entry.output_bytes = entry.output_bytes.saturating_add(to_u64(len));
        touch(entry, now);
        Ok(())
    }

    fn close(
        &mut self,
        id: BlockId,
        lifecycle: BlockLifecycle,
        ends_without_newline: bool,
        now: Timestamp,
    ) -> Result<(), DocumentError> {
        let position = self.position(id)?;
        let entry = &self.blocks[position];
        if !lifecycle.is_closed() {
            return Err(DocumentError::NotAClosingLifecycle(id));
        }
        if !entry.envelope.lifecycle.can_become(lifecycle) {
            return Err(DocumentError::BlockClosed(id));
        }
        if entry.open_children > 0 {
            return Err(DocumentError::OpenChildren(id));
        }
        if ends_without_newline && !entry.envelope.kind.is_terminal_region() {
            return Err(DocumentError::NotATerminalRegion(id));
        }
        let parent_position = match entry.envelope.parent {
            Some(parent) => Some(self.position(parent)?),
            None => None,
        };

        let entry = &mut self.blocks[position];
        entry.envelope.lifecycle = lifecycle;
        entry.ends_without_newline = ends_without_newline;
        if let Some(command) = &mut entry.command {
            command.ended_at = Some(now);
        }
        touch(entry, now);
        self.open_regions.retain(|region| *region != id);
        if let Some(parent_position) = parent_position {
            let parent = &mut self.blocks[parent_position];
            parent.open_children = parent.open_children.saturating_sub(1);
        }
        Ok(())
    }

    fn set_meta(
        &mut self,
        id: BlockId,
        meta: &CommandMetaUpdate,
        trust: Trust,
        now: Timestamp,
    ) -> Result<(), DocumentError> {
        let position = self.position(id)?;
        let entry = &mut self.blocks[position];
        let Some(command) = &mut entry.command else {
            return Err(DocumentError::NotACommand(id));
        };
        if entry.envelope.lifecycle.is_closed() {
            return Err(DocumentError::BlockClosed(id));
        }
        let current = match meta {
            CommandMetaUpdate::Command { .. } => command.command.as_ref().map(|old| old.trust),
            CommandMetaUpdate::Cwd(_) => command.cwd.as_ref().map(|old| old.trust),
            CommandMetaUpdate::Exit(_) => command.exit.map(|old| old.trust),
        };
        if current == Some(Trust::Verified) && trust == Trust::Unverified {
            return Err(DocumentError::WouldReplaceVerified(id));
        }
        match meta {
            CommandMetaUpdate::Command { text, lossy } => {
                command.command = Some(Labeled { value: text.clone(), trust });
                command.command_lossy = *lossy;
            }
            CommandMetaUpdate::Cwd(path) => {
                command.cwd = Some(Labeled { value: path.clone(), trust });
            }
            CommandMetaUpdate::Exit(exit) => {
                command.exit = Some(Labeled { value: *exit, trust });
            }
        }
        touch(entry, now);
        Ok(())
    }
}

/// Records a change: clients cache by `(id, revision)` (spec §7.2).
fn touch(entry: &mut BlockEntry, now: Timestamp) {
    entry.envelope.updated_at = now;
    entry.envelope.revision += 1;
}

fn to_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use console_domain::ResourceId;

    use super::*;

    const T0: Timestamp = Timestamp(1_000);
    const T1: Timestamp = Timestamp(2_000);

    fn document() -> Document {
        Document::new(DocumentId::new(), ResourceId::new())
    }

    fn open(kind: BlockKind, parent: Option<BlockId>) -> (BlockId, SegAction) {
        let id = BlockId::new();
        (id, SegAction::OpenBlock { id, kind, parent, trust: Trust::Verified })
    }

    fn close(id: BlockId) -> SegAction {
        SegAction::CloseBlock {
            id,
            lifecycle: BlockLifecycle::Finished,
            ends_without_newline: false,
        }
    }

    /// A document with one open command and its open output region.
    fn running_command() -> (Document, BlockId, BlockId) {
        let mut doc = document();
        let (command, action) = open(BlockKind::Command, None);
        doc.apply(&action, T0).unwrap();
        let (output, action) = open(BlockKind::TerminalOutput, Some(command));
        doc.apply(&action, T0).unwrap();
        (doc, command, output)
    }

    #[test]
    fn opening_builds_the_envelope() {
        let (doc, command, output) = running_command();
        doc.validate().unwrap();
        assert_eq!(doc.len(), 2);
        let entry = doc.get(output).unwrap();
        assert_eq!(entry.envelope.document_id, doc.id());
        assert_eq!(entry.envelope.parent, Some(command));
        assert_eq!(entry.envelope.kind, BlockKind::TerminalOutput);
        assert_eq!(entry.envelope.lifecycle, BlockLifecycle::Active);
        assert_eq!(entry.envelope.created_at, T0);
        assert_eq!(entry.envelope.revision, 0);
        assert!(matches!(entry.envelope.origin, ContentOrigin::Shell { .. }));
        assert!(entry.command.is_none());
        assert_eq!(doc.get(command).unwrap().command.as_ref().unwrap().started_at, T0);
        assert_eq!(doc.innermost_region().unwrap().envelope.id, output);
    }

    #[test]
    fn routing_counts_bytes_and_bumps_the_revision() {
        let (mut doc, _, output) = running_command();
        doc.apply(&SegAction::RouteOutput { block: output, len: 7 }, T1).unwrap();
        doc.apply(&SegAction::RouteOutput { block: output, len: 5 }, T1).unwrap();
        let entry = doc.get(output).unwrap();
        assert_eq!(entry.output_bytes, 12);
        assert_eq!(entry.envelope.revision, 2);
        assert_eq!(entry.envelope.updated_at, T1);
    }

    #[test]
    fn a_closed_block_never_receives_output_and_never_closes_twice() {
        let (mut doc, _, output) = running_command();
        doc.apply(&close(output), T1).unwrap();
        assert_eq!(
            doc.apply(&SegAction::RouteOutput { block: output, len: 1 }, T1),
            Err(DocumentError::BlockClosed(output))
        );
        assert_eq!(doc.apply(&close(output), T1), Err(DocumentError::BlockClosed(output)));
        let interrupted = SegAction::CloseBlock {
            id: output,
            lifecycle: BlockLifecycle::Interrupted,
            ends_without_newline: false,
        };
        assert_eq!(doc.apply(&interrupted, T1), Err(DocumentError::BlockClosed(output)));
        assert_eq!(doc.get(output).unwrap().output_bytes, 0);
        doc.validate().unwrap();
    }

    #[test]
    fn only_the_innermost_open_region_receives_output() {
        // An inner shell's prompt opens while the outer command's region stays open.
        let (mut doc, command, outer) = running_command();
        let (inner, action) = open(BlockKind::Prompt, Some(command));
        doc.apply(&action, T1).unwrap();
        doc.validate().unwrap();
        assert_eq!(doc.open_region_count(), 2);
        assert_eq!(doc.innermost_region().unwrap().envelope.id, inner);

        assert_eq!(
            doc.apply(&SegAction::RouteOutput { block: outer, len: 1 }, T1),
            Err(DocumentError::NotInnermostRegion { innermost: inner, requested: outer })
        );
        doc.apply(&SegAction::RouteOutput { block: inner, len: 3 }, T1).unwrap();

        // Once the inner region closes, the outer one is the innermost again.
        doc.apply(&close(inner), T1).unwrap();
        assert_eq!(doc.innermost_region().unwrap().envelope.id, outer);
        doc.apply(&SegAction::RouteOutput { block: outer, len: 1 }, T1).unwrap();
        doc.validate().unwrap();
    }

    #[test]
    fn parents_must_be_open_commands() {
        let mut doc = document();
        let (prompt, action) = open(BlockKind::Prompt, None);
        doc.apply(&action, T0).unwrap();
        doc.apply(&close(prompt), T0).unwrap();

        let missing = BlockId::new();
        let (block, action) = open(BlockKind::GenericOutput, Some(missing));
        assert_eq!(
            doc.apply(&action, T0),
            Err(DocumentError::InvalidParent { block, parent: missing })
        );
        // A prompt is not a container.
        let (block, action) = open(BlockKind::GenericOutput, Some(prompt));
        assert_eq!(
            doc.apply(&action, T0),
            Err(DocumentError::InvalidParent { block, parent: prompt })
        );
        // A closed command accepts no new children.
        let (command, action) = open(BlockKind::Command, None);
        doc.apply(&action, T0).unwrap();
        doc.apply(&close(command), T0).unwrap();
        let (block, action) = open(BlockKind::TerminalOutput, Some(command));
        assert_eq!(
            doc.apply(&action, T0),
            Err(DocumentError::InvalidParent { block, parent: command })
        );
        // Terminal output always belongs to a command.
        let (block, action) = open(BlockKind::TerminalOutput, None);
        assert_eq!(doc.apply(&action, T0), Err(DocumentError::MissingParent(block)));
        doc.validate().unwrap();
        assert_eq!(doc.len(), 2);
    }

    #[test]
    fn a_parent_cannot_close_before_its_children() {
        let (mut doc, command, output) = running_command();
        assert_eq!(doc.apply(&close(command), T1), Err(DocumentError::OpenChildren(command)));
        doc.apply(&close(output), T1).unwrap();
        doc.apply(&close(command), T1).unwrap();
        doc.validate().unwrap();
        assert_eq!(doc.get(command).unwrap().command.as_ref().unwrap().ended_at, Some(T1));
        assert!(doc.innermost_region().is_none());
    }

    #[test]
    fn closing_needs_a_closing_lifecycle_and_an_existing_block() {
        let (mut doc, _, output) = running_command();
        let stay_active = SegAction::CloseBlock {
            id: output,
            lifecycle: BlockLifecycle::Active,
            ends_without_newline: false,
        };
        assert_eq!(doc.apply(&stay_active, T1), Err(DocumentError::NotAClosingLifecycle(output)));
        let unknown = BlockId::new();
        assert_eq!(doc.apply(&close(unknown), T1), Err(DocumentError::UnknownBlock(unknown)));
        assert_eq!(doc.apply(&open(BlockKind::Command, None).1, T1), Ok(()));
        let duplicate = SegAction::OpenBlock {
            id: output,
            kind: BlockKind::Command,
            parent: None,
            trust: Trust::Verified,
        };
        assert_eq!(doc.apply(&duplicate, T1), Err(DocumentError::DuplicateBlock(output)));
    }

    #[test]
    fn metadata_is_set_on_open_commands_only_and_never_downgraded() {
        let (mut doc, command, output) = running_command();
        let set = |text: &str, trust| SegAction::SetCommandMeta {
            block: command,
            meta: CommandMetaUpdate::Command { text: text.into(), lossy: false },
            trust,
        };
        doc.apply(&set("ls", Trust::Unverified), T1).unwrap();
        // A verified value replaces an unverified one; label and value change together.
        doc.apply(&set("ls -la", Trust::Verified), T1).unwrap();
        assert_eq!(
            doc.apply(&set("rm -rf /", Trust::Unverified), T1),
            Err(DocumentError::WouldReplaceVerified(command))
        );
        let record = doc.get(command).unwrap().command.clone().unwrap();
        assert_eq!(
            record.command,
            Some(Labeled { value: "ls -la".into(), trust: Trust::Verified })
        );

        let on_region = SegAction::SetCommandMeta {
            block: output,
            meta: CommandMetaUpdate::Cwd("/tmp".into()),
            trust: Trust::Verified,
        };
        assert_eq!(doc.apply(&on_region, T1), Err(DocumentError::NotACommand(output)));

        doc.apply(&close(output), T1).unwrap();
        doc.apply(&close(command), T1).unwrap();
        assert_eq!(
            doc.apply(&set("late", Trust::Verified), T1),
            Err(DocumentError::BlockClosed(command))
        );
    }

    #[test]
    fn command_record_reports_status_and_domain_metadata() {
        let (mut doc, command, output) = running_command();
        let exit = SegAction::SetCommandMeta {
            block: command,
            meta: CommandMetaUpdate::Exit(ExitInfo::Code(3)),
            trust: Trust::Verified,
        };
        assert_eq!(
            doc.get(command).unwrap().command.as_ref().unwrap().status(BlockLifecycle::Active),
            CommandStatus::Running
        );
        doc.apply(&exit, T1).unwrap();
        doc.apply(&close(output), T1).unwrap();
        doc.apply(&close(command), T1).unwrap();
        let record = doc.get(command).unwrap().command.clone().unwrap();
        assert_eq!(record.status(BlockLifecycle::Finished), CommandStatus::Failed);
        let meta = record.to_meta(None);
        assert_eq!(meta.command, None);
        assert_eq!(meta.exit, Some(ExitInfo::Code(3)));
        assert_eq!(meta.duration_ms(), Some(1_000));
    }

    #[test]
    fn alt_screen_bytes_need_an_active_alt_screen() {
        let (mut doc, command, output) = running_command();
        assert_eq!(
            doc.apply(&SegAction::RouteAltScreen { len: 4 }, T1),
            Err(DocumentError::AltScreenNotActive)
        );
        assert_eq!(
            doc.apply(&SegAction::LeaveAltScreen, T1),
            Err(DocumentError::AltScreenNotActive)
        );
        assert_eq!(
            doc.apply(&SegAction::EnterAltScreen { command: Some(output) }, T1),
            Err(DocumentError::NotACommand(output))
        );
        doc.apply(&SegAction::EnterAltScreen { command: Some(command) }, T1).unwrap();
        assert_eq!(doc.alt_screen(), Some(AltScreen { command: Some(command) }));
        assert_eq!(
            doc.apply(&SegAction::EnterAltScreen { command: None }, T1),
            Err(DocumentError::AltScreenAlreadyActive)
        );
        doc.apply(&SegAction::RouteAltScreen { len: 4 }, T1).unwrap();
        doc.apply(&SegAction::LeaveAltScreen, T1).unwrap();
        assert_eq!(doc.alt_screen(), None);
        assert_eq!(doc.alt_screen_bytes(), 4);
        // No block received the alt-screen bytes.
        assert_eq!(doc.blocks().map(|entry| entry.output_bytes).sum::<u64>(), 0);
        doc.validate().unwrap();
    }

    #[test]
    fn clearing_needs_an_open_region_and_deletes_nothing() {
        let (mut doc, command, output) = running_command();
        doc.apply(&SegAction::RouteOutput { block: output, len: 9 }, T1).unwrap();
        doc.apply(&SegAction::ClearActiveScreen { block: output, scrollback: false }, T1).unwrap();
        doc.apply(&SegAction::ScrollPromptToTop, T1).unwrap();
        assert_eq!(doc.len(), 2);
        assert_eq!(doc.get(output).unwrap().envelope.revision, 2);
        assert_eq!(
            doc.apply(&SegAction::ClearActiveScreen { block: command, scrollback: true }, T1),
            Err(DocumentError::NotATerminalRegion(command))
        );
    }

    #[test]
    fn a_failed_action_leaves_the_document_unchanged() {
        let (mut doc, command, _) = running_command();
        let before = doc.blocks().cloned().collect::<Vec<_>>();
        assert!(doc.apply(&close(command), T1).is_err());
        assert!(doc.apply(&open(BlockKind::TerminalOutput, None).1, T1).is_err());
        assert_eq!(doc.blocks().cloned().collect::<Vec<_>>(), before);
        doc.validate().unwrap();
    }

    #[test]
    fn evicting_a_closed_command_removes_its_descendants_and_nothing_else() {
        // Prompt, Command { TerminalOutput, nested Prompt }, GenericOutput (still open).
        let mut doc = document();
        let (prompt, action) = open(BlockKind::Prompt, None);
        doc.apply(&action, T0).unwrap();
        doc.apply(&close(prompt), T0).unwrap();
        let (command, action) = open(BlockKind::Command, None);
        doc.apply(&action, T0).unwrap();
        let (output, action) = open(BlockKind::TerminalOutput, Some(command));
        doc.apply(&action, T0).unwrap();
        let (nested, action) = open(BlockKind::Prompt, Some(command));
        doc.apply(&action, T0).unwrap();
        doc.apply(&SegAction::RouteOutput { block: nested, len: 4 }, T0).unwrap();
        doc.apply(&close(nested), T0).unwrap();

        // Open blocks cannot go, and neither can unknown ones.
        assert_eq!(doc.evict(command), Err(DocumentError::BlockOpen(command)));
        assert_eq!(doc.evict(output), Err(DocumentError::BlockOpen(output)));
        let unknown = BlockId::new();
        assert_eq!(doc.evict(unknown), Err(DocumentError::UnknownBlock(unknown)));

        doc.apply(&close(output), T0).unwrap();
        doc.apply(&close(command), T0).unwrap();
        let (generic, action) = open(BlockKind::GenericOutput, None);
        doc.apply(&action, T0).unwrap();

        let evicted = doc.evict(command).unwrap();
        let evicted_ids: Vec<BlockId> = evicted.iter().map(|entry| entry.envelope.id).collect();
        assert_eq!(evicted_ids, vec![command, output, nested], "in document order");
        assert_eq!(evicted[2].output_bytes, 4, "the evicted entries are handed back whole");

        doc.validate().unwrap();
        let left: Vec<BlockId> = doc.blocks().map(|entry| entry.envelope.id).collect();
        assert_eq!(left, vec![prompt, generic]);
        assert_eq!(doc.get(command), None);
        assert_eq!(doc.evict(command), Err(DocumentError::UnknownBlock(command)));

        // The live region is untouched and still receives output.
        doc.apply(&SegAction::RouteOutput { block: generic, len: 2 }, T1).unwrap();
        assert_eq!(doc.innermost_region().unwrap().envelope.id, generic);

        // A single closed child can go while its siblings stay.
        assert_eq!(doc.evict(prompt).unwrap().len(), 1);
        assert_eq!(doc.len(), 1);
        doc.validate().unwrap();
    }

    #[test]
    fn evicting_the_alt_screens_command_clears_the_reference() {
        // A TUI crashed: its command closed while the terminal is still in the alt screen.
        let (mut doc, command, output) = running_command();
        doc.apply(&SegAction::EnterAltScreen { command: Some(command) }, T1).unwrap();
        doc.apply(&close(output), T1).unwrap();
        doc.apply(&close(command), T1).unwrap();
        assert_eq!(doc.evict(command).unwrap().len(), 2);
        assert_eq!(doc.alt_screen(), Some(AltScreen { command: None }));
        assert!(doc.is_empty());
        doc.validate().unwrap();
    }

    /// A trust label, with `Verified` three times as likely.
    fn any_trust() -> impl proptest::strategy::Strategy<Value = Trust> {
        proptest::sample::select(vec![
            Trust::Verified,
            Trust::Verified,
            Trust::Verified,
            Trust::Unverified,
        ])
    }

    /// The entry as it must be after verification was revoked: labels, and nothing else.
    fn revoked(entry: &BlockEntry) -> BlockEntry {
        let mut expected = entry.clone();
        expected.envelope.trust = Trust::Unverified;
        if let Some(command) = &mut expected.command {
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
        expected
    }

    proptest::proptest! {
        /// After `revoke_verification` no block and no field is `Verified`, nothing else
        /// differs, and a second call changes nothing.
        #[test]
        fn revoking_verification_changes_labels_and_nothing_else(
            commands in proptest::collection::vec(
                (
                    any_trust(),
                    proptest::option::of(any_trust()),
                    proptest::option::of(any_trust()),
                    proptest::option::of(any_trust()),
                    proptest::prelude::any::<bool>(),
                    any_trust(),
                ),
                0..8,
            ),
        ) {
            // Commands with an output region each, closed and followed by a loose block,
            // or left open as the last one; every label drawn at random.
            let mut doc = document();
            for (trust, text, cwd, exit, closed, loose) in commands {
                let command = BlockId::new();
                let opening =
                    SegAction::OpenBlock { id: command, kind: BlockKind::Command, parent: None, trust };
                doc.apply(&opening, T0).unwrap();
                let (output, action) = open(BlockKind::TerminalOutput, Some(command));
                doc.apply(&action, T0).unwrap();
                doc.apply(&SegAction::RouteOutput { block: output, len: 3 }, T0).unwrap();
                let metas = [
                    text.map(|trust| {
                        (CommandMetaUpdate::Command { text: "ls".to_owned(), lossy: false }, trust)
                    }),
                    cwd.map(|trust| (CommandMetaUpdate::Cwd("/tmp".to_owned()), trust)),
                    exit.map(|trust| (CommandMetaUpdate::Exit(ExitInfo::Code(1)), trust)),
                ];
                for (meta, trust) in metas.into_iter().flatten() {
                    doc.apply(&SegAction::SetCommandMeta { block: command, meta, trust }, T0).unwrap();
                }
                if !closed {
                    break;
                }
                doc.apply(&close(output), T0).unwrap();
                doc.apply(&close(command), T0).unwrap();
                let generic = BlockId::new();
                let opening = SegAction::OpenBlock {
                    id: generic,
                    kind: BlockKind::GenericOutput,
                    parent: None,
                    trust: loose,
                };
                doc.apply(&opening, T0).unwrap();
                doc.apply(&close(generic), T0).unwrap();
            }
            let before: Vec<BlockEntry> = doc.blocks().cloned().collect();
            let expected: Vec<BlockEntry> = before.iter().map(revoked).collect();
            let labelled = before.iter().zip(&expected).filter(|(was, is)| was != is).count();

            proptest::prop_assert_eq!(doc.revoke_verification(), labelled);
            let after: Vec<BlockEntry> = doc.blocks().cloned().collect();
            proptest::prop_assert_eq!(&after, &expected);
            for entry in &after {
                proptest::prop_assert_eq!(entry.envelope.trust, Trust::Unverified);
                if let Some(command) = &entry.command {
                    let labels = [
                        command.command.as_ref().map(|text| text.trust),
                        command.cwd.as_ref().map(|cwd| cwd.trust),
                        command.exit.map(|exit| exit.trust),
                    ];
                    proptest::prop_assert!(!labels.contains(&Some(Trust::Verified)));
                }
            }
            doc.validate().unwrap();

            proptest::prop_assert_eq!(doc.revoke_verification(), 0);
            let again: Vec<BlockEntry> = doc.blocks().cloned().collect();
            proptest::prop_assert_eq!(again, after);
        }
    }
}
