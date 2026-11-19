//! The document replica of one surface and its synchronization state (spec §7.4 kind 1).
//!
//! A client subscribes to a document and receives snapshot pages followed by deltas, or only
//! the deltas after a sequence number it holds (`resume_after`). Deltas arrive in sequence
//! without gaps. A gap, an inconsistent delta, a daemon that ended the subscription, or a new
//! daemon instance means: subscribe again.

use console_domain::document::{Delta, Document, DocumentError};
use console_protocol::client::{SnapshotAssembler, pb};
use console_protocol::common::ConvertError;

/// The 16 random bytes a daemon chooses at start (`HelloAck.daemon_instance_id`). Sequence
/// numbers and subscriptions mean something only within one instance.
pub type DaemonInstance = [u8; 16];

/// Where a replica stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    /// Never subscribed, or reset: nothing to show.
    Idle,
    /// A subscription was sent; waiting for the snapshot or the deltas after it.
    Loading,
    /// Up to date; deltas apply as they arrive.
    Live,
    /// The replica cannot continue: [`DocumentModel::begin_subscribe`] must be called and the
    /// subscription sent again.
    Stale,
}

/// A snapshot page or delta that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    /// The delta skips sequence numbers. The replica keeps its document and resumes after it.
    #[error("delta {got} skips ahead of {expected}")]
    Gap {
        /// The sequence number that was next.
        expected: u64,
        /// The one that arrived.
        got: u64,
    },
    /// No document is held and no snapshot is being received.
    #[error("no document to apply a delta to")]
    NoDocument,
    /// The delta contradicts the document. The replica dropped it.
    #[error("delta does not apply: {0}")]
    Inconsistent(#[from] DocumentError),
    /// A snapshot page is out of order or malformed. The replica dropped the snapshot.
    #[error("snapshot page rejected: {0}")]
    Page(#[from] ConvertError),
}

/// What [`DocumentModel::apply`] did with a delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The delta was applied.
    Applied,
    /// The delta is at or before the replica's sequence number (it was already applied).
    Ignored,
}

/// One surface's document replica and the rules for keeping it in step with the daemon.
#[derive(Debug)]
pub struct DocumentModel {
    document: Option<Document>,
    assembler: SnapshotAssembler,
    state: SyncState,
    instance: Option<DaemonInstance>,
    /// A snapshot is being received; the held document (if any) is replaced when it is whole.
    receiving: bool,
}

impl Default for DocumentModel {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentModel {
    /// A replica with no document, [`SyncState::Idle`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            document: None,
            assembler: SnapshotAssembler::new(),
            state: SyncState::Idle,
            instance: None,
            receiving: false,
        }
    }

    /// The synchronization state.
    #[must_use]
    pub fn state(&self) -> SyncState {
        self.state
    }

    /// The replicated document, once a snapshot arrived.
    #[must_use]
    pub fn document(&self) -> Option<&Document> {
        self.document.as_ref()
    }

    /// Records the daemon instance of the current connection. Returns true, and drops the
    /// document and any partial snapshot, when it differs from the one seen before (spec §7.4:
    /// a new daemon instance means subscribe again); the state becomes
    /// [`SyncState::Stale`] unless nothing had been received.
    pub fn bind_instance(&mut self, instance: DaemonInstance) -> bool {
        let changed = self.instance.is_some_and(|known| known != instance);
        self.instance = Some(instance);
        if changed {
            self.reset();
            self.state = SyncState::Stale;
        }
        changed
    }

    /// Forgets the document and the subscription: [`SyncState::Idle`].
    pub fn reset(&mut self) {
        self.document = None;
        self.assembler = SnapshotAssembler::new();
        self.receiving = false;
        self.state = SyncState::Idle;
    }

    /// Prepares a (new) subscription and returns its `resume_after`: the sequence number of
    /// the held document when it can be resumed, otherwise `None` and the document is dropped.
    /// The state becomes [`SyncState::Loading`]. Call it when sending `subscribe_document`.
    pub fn begin_subscribe(&mut self) -> Option<u64> {
        self.assembler = SnapshotAssembler::new();
        self.receiving = false;
        self.state = SyncState::Loading;
        // A delta that contradicted the document dropped it, so a held document can resume.
        self.document.as_ref().map(Document::seq)
    }

    /// The daemon's answer to `subscribe_document` (`DocumentSubscribed`): `snapshot` says
    /// pages follow; otherwise only deltas after `seq` do, and the held document is current
    /// when its sequence number is `seq`.
    pub fn on_subscribed(&mut self, snapshot: bool, seq: u64) {
        if snapshot {
            self.assembler = SnapshotAssembler::new();
            self.receiving = true;
        } else if let Some(document) = &self.document {
            if document.seq() == seq {
                self.state = SyncState::Live;
            }
        } else {
            // A resume without a document: ask again from scratch.
            self.state = SyncState::Stale;
        }
    }

    /// Adds a snapshot page. Returns true when the snapshot is whole and was installed
    /// (replacing any held document): the state is then [`SyncState::Live`].
    pub fn push_page(&mut self, page: pb::DocumentSnapshotPage) -> Result<bool, SyncError> {
        match self.assembler.push(page) {
            Ok(None) => {
                self.receiving = true;
                Ok(false)
            }
            Ok(Some(snapshot)) => match Document::from_snapshot(snapshot) {
                Ok(document) => Ok(self.install(document)),
                Err(error) => Err(self.fail(error.into())),
            },
            Err(error) => Err(self.fail(error.into())),
        }
    }

    /// Installs a complete snapshot. Returns true.
    pub fn install(&mut self, document: Document) -> bool {
        self.document = Some(document);
        self.receiving = false;
        self.state = SyncState::Live;
        true
    }

    /// Applies the next delta.
    ///
    /// - At or below the held sequence number: [`Applied::Ignored`].
    /// - Above the next one: [`SyncError::Gap`]; the document is kept and the state is
    ///   [`SyncState::Stale`], so the next subscription resumes after it.
    /// - Not applicable to the document, or no document: the document is dropped and the state
    ///   is [`SyncState::Stale`].
    pub fn apply(&mut self, delta: &Delta) -> Result<Applied, SyncError> {
        if self.receiving {
            // Deltas follow the snapshot; one before it is whole belongs to nothing we hold.
            return Err(self.fail(SyncError::NoDocument));
        }
        let Some(document) = self.document.as_mut() else {
            return Err(self.fail(SyncError::NoDocument));
        };
        if delta.document != document.id() {
            return Err(self.fail(DocumentError::WrongDocument.into()));
        }
        let expected = document.seq() + 1;
        if delta.seq < expected {
            return Ok(Applied::Ignored);
        }
        if delta.seq > expected {
            self.state = SyncState::Stale;
            return Err(SyncError::Gap { expected, got: delta.seq });
        }
        match document.apply(delta) {
            Ok(()) => {
                self.state = SyncState::Live;
                Ok(Applied::Applied)
            }
            Err(error) => Err(self.fail(error.into())),
        }
    }

    /// The daemon ended the subscription (the client fell behind its queue, or the document
    /// was deleted): the document is kept for a resume and the state is [`SyncState::Stale`].
    pub fn on_unsubscribed(&mut self) {
        self.state = SyncState::Stale;
    }

    /// Drops the document (it cannot be trusted) and goes stale.
    fn fail(&mut self, error: SyncError) -> SyncError {
        self.document = None;
        self.assembler = SnapshotAssembler::new();
        self.receiving = false;
        self.state = SyncState::Stale;
        error
    }
}

#[cfg(test)]
mod tests {
    use console_domain::document::NewCell;
    use console_domain::ids::{CellId, DocumentId, SurfaceId};
    use console_protocol::client::snapshot_pages;

    use super::*;

    fn server() -> Document {
        Document::new(DocumentId::new(), SurfaceId::new())
    }

    fn add(document: &mut Document, text: &str) -> Delta {
        let after = document.cells().last().map(|c| c.id);
        document.insert_cell(CellId::new(), after, NewCell::Command(text.into())).unwrap()
    }

    fn live_replica(server: &Document) -> DocumentModel {
        let mut model = DocumentModel::new();
        assert_eq!(model.begin_subscribe(), None);
        model.on_subscribed(true, server.seq());
        for page in snapshot_pages(&server.snapshot(), 64 * 1024).unwrap() {
            model.push_page(page).unwrap();
        }
        model
    }

    #[test]
    fn a_snapshot_then_deltas_reproduce_the_daemons_document() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        assert_eq!(model.state(), SyncState::Live);
        for text in ["two", "three"] {
            let delta = add(&mut daemon, text);
            assert_eq!(model.apply(&delta), Ok(Applied::Applied));
        }
        assert_eq!(model.document(), Some(&daemon));
    }

    #[test]
    fn a_snapshot_in_several_pages_is_installed_with_the_last() {
        let mut daemon = server();
        for i in 0..20 {
            add(&mut daemon, &format!("command {i}"));
        }
        let mut model = DocumentModel::new();
        assert_eq!(model.begin_subscribe(), None);
        model.on_subscribed(true, daemon.seq());
        let pages = snapshot_pages(&daemon.snapshot(), 200).unwrap();
        assert!(pages.len() > 2);
        let last = pages.len() - 1;
        for (i, page) in pages.into_iter().enumerate() {
            assert_eq!(model.push_page(page), Ok(i == last));
            assert_eq!(model.state(), if i == last { SyncState::Live } else { SyncState::Loading });
        }
        assert_eq!(model.document(), Some(&daemon));
    }

    #[test]
    fn a_gap_keeps_the_document_and_resumes_after_it() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        let _missed = add(&mut daemon, "two");
        let ahead = add(&mut daemon, "three");
        assert_eq!(model.apply(&ahead), Err(SyncError::Gap { expected: 2, got: 3 }));
        assert_eq!(model.state(), SyncState::Stale);
        assert_eq!(model.begin_subscribe(), Some(1));
        assert_eq!(model.state(), SyncState::Loading);
        // The daemon resumes with the missed deltas.
        model.on_subscribed(false, 3);
        assert_eq!(model.state(), SyncState::Loading);
    }

    #[test]
    fn a_resume_with_deltas_catches_up() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        let missed = add(&mut daemon, "two");
        let next = add(&mut daemon, "three");
        assert!(model.apply(&next).is_err());
        assert_eq!(model.begin_subscribe(), Some(1));
        model.on_subscribed(false, 3);
        assert_eq!(model.apply(&missed), Ok(Applied::Applied));
        assert_eq!(model.apply(&next), Ok(Applied::Applied));
        assert_eq!(model.state(), SyncState::Live);
        assert_eq!(model.document(), Some(&daemon));
    }

    #[test]
    fn a_resume_that_finds_nothing_new_is_live_at_once() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        model.on_unsubscribed();
        assert_eq!(model.begin_subscribe(), Some(1));
        model.on_subscribed(false, 1);
        assert_eq!(model.state(), SyncState::Live);
    }

    #[test]
    fn an_old_delta_is_ignored() {
        let mut daemon = server();
        let first = add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        assert_eq!(model.apply(&first), Ok(Applied::Ignored));
        assert_eq!(model.state(), SyncState::Live);
    }

    #[test]
    fn a_delta_that_contradicts_the_document_drops_it() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        let mut bad = add(&mut daemon, "two");
        bad.changes.clear();
        assert!(matches!(model.apply(&bad), Err(SyncError::Inconsistent(_))));
        assert_eq!(model.state(), SyncState::Stale);
        assert!(model.document().is_none());
        assert_eq!(model.begin_subscribe(), None);
    }

    #[test]
    fn a_delta_without_a_document_asks_for_a_new_subscription() {
        let mut daemon = server();
        let delta = add(&mut daemon, "one");
        let mut model = DocumentModel::new();
        assert_eq!(model.apply(&delta), Err(SyncError::NoDocument));
        assert_eq!(model.state(), SyncState::Stale);
    }

    #[test]
    fn a_new_daemon_instance_drops_everything() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut model = live_replica(&daemon);
        assert!(!model.bind_instance([1; 16]));
        assert!(!model.bind_instance([1; 16]));
        assert_eq!(model.state(), SyncState::Live);
        assert!(model.bind_instance([2; 16]));
        assert_eq!(model.state(), SyncState::Stale);
        assert!(model.document().is_none());
        assert_eq!(model.begin_subscribe(), None);
    }

    #[test]
    fn a_page_out_of_order_discards_the_snapshot() {
        let mut daemon = server();
        for i in 0..10 {
            add(&mut daemon, &format!("command {i}"));
        }
        let pages = snapshot_pages(&daemon.snapshot(), 100).unwrap();
        let mut model = DocumentModel::new();
        model.begin_subscribe();
        model.on_subscribed(true, daemon.seq());
        assert!(matches!(model.push_page(pages[1].clone()), Err(SyncError::Page(_))));
        assert_eq!(model.state(), SyncState::Stale);
    }

    #[test]
    fn a_snapshot_replaces_the_document_only_when_whole() {
        let mut daemon = server();
        for i in 0..10 {
            add(&mut daemon, &format!("command {i}"));
        }
        let mut model = live_replica(&daemon);
        let before = model.document().cloned();
        model.on_unsubscribed();
        model.begin_subscribe();
        // `begin_subscribe` resumed (document kept); the daemon answers with a snapshot instead.
        model.on_subscribed(true, daemon.seq());
        let pages = snapshot_pages(&daemon.snapshot(), 100).unwrap();
        assert!(model.push_page(pages[0].clone()).is_ok());
        assert_eq!(model.document(), before.as_ref());
    }
}
