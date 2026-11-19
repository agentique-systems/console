//! The publisher of one document's metadata (spec §7.4 kind 1).
//!
//! It keeps the encoded deltas of the document's recent past, newest last, within a byte budget
//! (the **resume buffer**; the newest delta is always kept), and for each subscriber only where
//! that subscriber stands: the snapshot pages it still has to receive and the sequence number of
//! the next delta. A subscriber that falls behind the oldest kept delta is **overrun**: its
//! subscription ends and the client subscribes again (client.md "`unsubscribed`"). Memory is
//! therefore the resume buffer, plus one snapshot per sequence number at which clients
//! subscribed and have not yet received all pages (shared by those clients), plus a few words
//! per subscriber (spec §6.5 "nothing unbounded").

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use console_domain::document::{Delta, Document};
use console_domain::ids::DocumentId;
use console_protocol::client::{self, pb};
use prost::Message;

use crate::SyncError;

/// The subscriber needs a delta the document no longer keeps. Its subscription has been
/// removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Overrun;

/// What a subscriber receives next from its document: a snapshot page or a delta, or
/// [`Overrun`].
pub(crate) type Pull = Result<pb::server_message::Body, Overrun>;

/// One kept delta, encoded once for every subscriber.
#[derive(Debug)]
struct Kept {
    seq: u64,
    delta: pb::DocumentDelta,
    bytes: usize,
}

/// Where one subscriber stands.
#[derive(Debug)]
struct Subscriber {
    /// Snapshot pages still to send, from the index; `None` once all were sent or when the
    /// subscription resumed.
    pages: Option<(Arc<[pb::DocumentSnapshotPage]>, usize)>,
    /// The sequence number of the next delta to send.
    next_seq: u64,
}

/// The publisher of one document. See the module documentation.
#[derive(Debug)]
pub(crate) struct DocumentPublisher<C> {
    id: DocumentId,
    /// The sequence number of the last delta published.
    seq: u64,
    kept: VecDeque<Kept>,
    kept_bytes: usize,
    resume_bytes: usize,
    page_target: usize,
    /// The snapshot pages at `seq`, while a client that subscribed at `seq` may share them.
    pages: Option<Arc<[pb::DocumentSnapshotPage]>>,
    subscribers: BTreeMap<C, Subscriber>,
}

impl<C: Copy + Ord> DocumentPublisher<C> {
    /// A publisher for a document whose last delta has sequence number `seq`, with nothing kept.
    pub(crate) fn new(id: DocumentId, seq: u64, resume_bytes: usize, page_target: usize) -> Self {
        Self {
            id,
            seq,
            kept: VecDeque::new(),
            kept_bytes: 0,
            resume_bytes,
            page_target,
            pages: None,
            subscribers: BTreeMap::new(),
        }
    }

    /// The sequence number of the last delta published.
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    /// Encoded bytes of the kept deltas.
    pub(crate) fn kept_bytes(&self) -> usize {
        self.kept_bytes
    }

    /// True when no client is subscribed.
    pub(crate) fn is_idle(&self) -> bool {
        self.subscribers.is_empty()
    }

    /// The subscribed clients.
    pub(crate) fn subscribers(&self) -> impl Iterator<Item = C> + '_ {
        self.subscribers.keys().copied()
    }

    /// Keeps the next delta of the document and drops the oldest ones beyond the budget.
    pub(crate) fn publish(&mut self, delta: &Delta) -> Result<(), SyncError> {
        let expected = self.seq + 1;
        if delta.document != self.id || delta.seq != expected {
            return Err(SyncError::OutOfSequence {
                document: delta.document,
                expected,
                got: delta.seq,
            });
        }
        let wire = pb::DocumentDelta::try_from(delta)?;
        let bytes = wire.encoded_len();
        self.kept.push_back(Kept { seq: delta.seq, delta: wire, bytes });
        self.kept_bytes += bytes;
        while self.kept_bytes > self.resume_bytes && self.kept.len() > 1 {
            if let Some(oldest) = self.kept.pop_front() {
                self.kept_bytes -= oldest.bytes;
            }
        }
        self.seq = delta.seq;
        self.pages = None;
        Ok(())
    }

    /// Subscribes `client` (again): with `resume_after` when the deltas after it are kept,
    /// otherwise with a snapshot of `document`, which must be this publisher's document at its
    /// sequence number.
    pub(crate) fn subscribe(
        &mut self,
        client: C,
        document: &Document,
        resume_after: Option<u64>,
    ) -> Result<pb::DocumentSubscribed, SyncError> {
        if document.id() != self.id || document.seq() != self.seq {
            return Err(SyncError::OutOfStep {
                document: document.id(),
                published: self.seq,
                given: document.seq(),
            });
        }
        let oldest = self.kept.front().map(|kept| kept.seq);
        let resumable = resume_after.filter(|&after| {
            after == self.seq
                || (after < self.seq && oldest.is_some_and(|first| first <= after + 1))
        });
        if let Some(after) = resumable {
            self.subscribers.insert(client, Subscriber { pages: None, next_seq: after + 1 });
            return Ok(pb::DocumentSubscribed { snapshot: false, seq: after });
        }
        let pages = match &self.pages {
            Some(pages) => Arc::clone(pages),
            None => {
                let pages: Arc<[_]> =
                    client::snapshot_pages(&document.snapshot(), self.page_target)?.into();
                self.pages = Some(Arc::clone(&pages));
                pages
            }
        };
        let subscriber = Subscriber { pages: Some((pages, 0)), next_seq: self.seq + 1 };
        self.subscribers.insert(client, subscriber);
        Ok(pb::DocumentSubscribed { snapshot: true, seq: self.seq })
    }

    /// Ends the subscription of `client`; false when it had none.
    pub(crate) fn unsubscribe(&mut self, client: C) -> bool {
        let removed = self.subscribers.remove(&client).is_some();
        self.release_pages();
        removed
    }

    /// Drops the shared snapshot pages once no subscriber still has some of them to receive; a
    /// later subscriber at the same sequence number builds them again.
    fn release_pages(&mut self) {
        if self.pages.as_ref().is_some_and(|pages| Arc::strong_count(pages) == 1) {
            self.pages = None;
        }
    }

    /// The next message for `client`, if any: the next snapshot page, then the deltas in order.
    pub(crate) fn pull(&mut self, client: C) -> Option<Pull> {
        let subscriber = self.subscribers.get_mut(&client)?;
        if let Some((pages, index)) = subscriber.pages.take()
            && let Some(page) = pages.get(index).cloned()
        {
            if index + 1 < pages.len() {
                subscriber.pages = Some((pages, index + 1));
            } else {
                drop(pages);
                self.release_pages();
            }
            return Some(Ok(pb::server_message::Body::SnapshotPage(page)));
        }
        if subscriber.next_seq > self.seq {
            return None;
        }
        let kept = self
            .kept
            .front()
            .and_then(|first| usize::try_from(subscriber.next_seq.checked_sub(first.seq)?).ok())
            .and_then(|index| self.kept.get(index));
        match kept {
            Some(kept) => {
                subscriber.next_seq += 1;
                Some(Ok(pb::server_message::Body::Delta(kept.delta.clone())))
            }
            None => {
                self.subscribers.remove(&client);
                Some(Err(Overrun))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::document::NewCell;
    use console_domain::ids::{CellId, SurfaceId};
    use pb::server_message::Body;

    use super::*;

    fn server() -> Document {
        Document::new(DocumentId::new(), SurfaceId::new())
    }

    fn add(document: &mut Document, text: &str) -> Delta {
        let after = document.cells().last().map(|c| c.id);
        document.insert_cell(CellId::new(), after, NewCell::Command(text.into())).unwrap()
    }

    fn publisher(document: &Document, resume_bytes: usize) -> DocumentPublisher<u32> {
        DocumentPublisher::new(document.id(), document.seq(), resume_bytes, 64 * 1024)
    }

    fn drain(publisher: &mut DocumentPublisher<u32>, client: u32) -> Vec<Body> {
        let mut out = Vec::new();
        while let Some(pull) = publisher.pull(client) {
            match pull {
                Ok(body) => out.push(body),
                Err(Overrun) => panic!("overrun"),
            }
        }
        out
    }

    fn seqs(bodies: &[Body]) -> Vec<u64> {
        bodies
            .iter()
            .filter_map(|b| match b {
                Body::Delta(d) => Some(d.seq),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_new_subscriber_gets_a_snapshot_then_every_delta_in_order() {
        let mut daemon = server();
        add(&mut daemon, "one");
        let mut publisher = publisher(&daemon, 1 << 20);
        let reply = publisher.subscribe(1, &daemon, None).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: true, seq: 1 });
        for text in ["two", "three"] {
            publisher.publish(&add(&mut daemon, text)).unwrap();
        }
        let bodies = drain(&mut publisher, 1);
        assert!(matches!(&bodies[0], Body::SnapshotPage(p) if p.seq == 1 && !p.more));
        assert_eq!(seqs(&bodies), [2, 3]);
        assert!(publisher.pull(1).is_none(), "up to date");
    }

    #[test]
    fn a_resume_gets_only_the_deltas_after_it() {
        let mut daemon = server();
        let mut publisher = publisher(&daemon, 1 << 20);
        for i in 0..5 {
            publisher.publish(&add(&mut daemon, &format!("c{i}"))).unwrap();
        }
        let reply = publisher.subscribe(7, &daemon, Some(2)).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: false, seq: 2 });
        assert_eq!(seqs(&drain(&mut publisher, 7)), [3, 4, 5]);
        let reply = publisher.subscribe(8, &daemon, Some(5)).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: false, seq: 5 }, "nothing missed");
        assert!(publisher.pull(8).is_none());
    }

    #[test]
    fn a_resume_beyond_the_kept_deltas_or_from_the_future_gets_a_snapshot() {
        let mut daemon = server();
        let mut publisher = publisher(&daemon, 1);
        for i in 0..5 {
            publisher.publish(&add(&mut daemon, &format!("c{i}"))).unwrap();
        }
        assert_eq!(publisher.kept.len(), 1, "the newest delta is always kept");
        let reply = publisher.subscribe(1, &daemon, Some(4)).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: false, seq: 4 });
        let reply = publisher.subscribe(2, &daemon, Some(3)).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: true, seq: 5 });
        let reply = publisher.subscribe(3, &daemon, Some(99)).unwrap();
        assert_eq!(reply, pb::DocumentSubscribed { snapshot: true, seq: 5 });
        assert!(Arc::ptr_eq(
            &publisher.subscribers[&2].pages.as_ref().unwrap().0,
            &publisher.subscribers[&3].pages.as_ref().unwrap().0
        ));
    }

    #[test]
    fn a_subscriber_behind_the_kept_deltas_is_overrun() {
        let mut daemon = server();
        let mut publisher = publisher(&daemon, 0);
        publisher.subscribe(1, &daemon, None).unwrap();
        drain(&mut publisher, 1);
        publisher.publish(&add(&mut daemon, "a")).unwrap();
        publisher.publish(&add(&mut daemon, "b")).unwrap();
        assert!(matches!(publisher.pull(1), Some(Err(Overrun))));
        assert!(publisher.is_idle(), "the overrun subscription is removed");
        assert!(publisher.pull(1).is_none());
    }

    #[test]
    fn the_resume_buffer_stays_within_its_budget() {
        let mut daemon = server();
        let budget = 2_000;
        let mut publisher = publisher(&daemon, budget);
        for i in 0..200 {
            publisher.publish(&add(&mut daemon, &format!("command number {i}"))).unwrap();
            assert!(publisher.kept_bytes() <= budget);
            let total: usize = publisher.kept.iter().map(|k| k.bytes).sum();
            assert_eq!(total, publisher.kept_bytes());
            assert_eq!(publisher.kept.back().map(|k| k.seq), Some(publisher.seq()));
        }
        assert!(publisher.kept.len() > 1);
    }

    #[test]
    fn deltas_out_of_sequence_or_of_another_document_are_refused() {
        let mut daemon = server();
        let mut publisher = publisher(&daemon, 1 << 20);
        let _skipped = add(&mut daemon, "a");
        let next = add(&mut daemon, "b");
        assert!(matches!(
            publisher.publish(&next),
            Err(SyncError::OutOfSequence { expected: 1, got: 2, .. })
        ));
        let mut other = server();
        assert!(publisher.publish(&add(&mut other, "x")).is_err());
        assert!(matches!(
            publisher.subscribe(1, &daemon, None),
            Err(SyncError::OutOfStep { published: 0, given: 2, .. })
        ));
    }

    #[test]
    fn a_large_snapshot_comes_in_pages() {
        let mut daemon = server();
        for i in 0..50 {
            add(&mut daemon, &format!("a long enough command {i}"));
        }
        let mut publisher = DocumentPublisher::<u32>::new(daemon.id(), daemon.seq(), 1 << 20, 300);
        publisher.subscribe(1, &daemon, None).unwrap();
        let bodies = drain(&mut publisher, 1);
        assert!(bodies.len() > 3);
        for (i, body) in bodies.iter().enumerate() {
            let Body::SnapshotPage(page) = body else { panic!("a page") };
            assert_eq!(page.page as usize, i);
            assert_eq!(page.more, i + 1 < bodies.len());
        }
        assert!(publisher.pages.is_none(), "pages nobody still receives are dropped");

        publisher.subscribe(2, &daemon, None).unwrap();
        publisher.subscribe(3, &daemon, None).unwrap();
        assert!(publisher.pages.is_some());
        publisher.unsubscribe(2);
        assert!(publisher.pages.is_some(), "client 3 still receives them");
        publisher.unsubscribe(3);
        assert!(publisher.pages.is_none());
    }
}
