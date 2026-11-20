use console_domain::document::NewCell;
use console_domain::ids::{CellId, SurfaceId};
use console_domain::kernel::TerminalSize;
use console_domain::output::StyledText;
use console_domain::screen::{Cursor, ScreenModes, ScreenRow};

use super::*;

fn document() -> Document {
    Document::new(DocumentId::new(), SurfaceId::new())
}

fn add(document: &mut Document, text: &str) -> Delta {
    let after = document.cells().last().map(|c| c.id);
    document.insert_cell(CellId::new(), after, NewCell::Command(text.into())).unwrap()
}

fn reset(run: RunId, rows: &[(u16, &str)]) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset: true,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate: false,
        cursor: Cursor::default(),
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: rows
            .iter()
            .map(|(i, t)| (*i, ScreenRow { text: StyledText::plain(*t).unwrap(), wrapped: false }))
            .collect(),
        more: false,
    }
}

fn drain(sync: &mut SyncService<u32>, client: u32) -> Vec<StreamBody> {
    std::iter::from_fn(|| sync.next(client)).collect()
}

fn kind(body: &StreamBody) -> &'static str {
    match body {
        StreamBody::SnapshotPage(_) => "page",
        StreamBody::Delta(_) => "delta",
        StreamBody::Screen(_) => "screen",
        StreamBody::KernelSessionChanged(_) => "kernel",
        StreamBody::Unsubscribed(_) => "unsubscribed",
        _ => "other",
    }
}

fn reason(body: &StreamBody) -> Option<pb::UnsubscribedReason> {
    match body {
        StreamBody::Unsubscribed(u) => pb::UnsubscribedReason::try_from(u.reason).ok(),
        _ => None,
    }
}

#[test]
fn a_clients_subscriptions_take_turns() {
    let mut doc = document();
    for i in 0..30 {
        add(&mut doc, &format!("a long enough command text {i}"));
    }
    let limits = SyncLimits { message_target: 400, ..SyncLimits::default() };
    let mut sync = SyncService::new(limits);
    let run = RunId::new();
    sync.subscribe_document(1, &doc, None).unwrap();
    assert!(sync.subscribe_screen(1, run));
    let wide = "y".repeat(70);
    let rows: Vec<(u16, &str)> = (0..24).map(|i| (i, wide.as_str())).collect();
    assert_eq!(sync.screen_update(&reset(run, &rows)).unwrap(), [1]);
    let kinds: Vec<&str> = drain(&mut sync, 1).iter().map(kind).collect();
    assert!(kinds.len() > 6);
    assert_eq!(&kinds[..4], ["page", "screen", "page", "screen"], "{kinds:?}");
}

#[test]
fn an_overrun_subscriber_is_told_and_resumes_with_a_snapshot() {
    let mut daemon = document();
    let limits = SyncLimits { resume_bytes: 0, ..SyncLimits::default() };
    let mut sync = SyncService::new(limits);
    sync.subscribe_document(1, &daemon, None).unwrap();
    drain(&mut sync, 1);
    for text in ["a", "b", "c"] {
        assert_eq!(sync.publish(&add(&mut daemon, text)).clients, [1]);
    }
    let bodies = drain(&mut sync, 1);
    assert_eq!(bodies.len(), 1);
    assert_eq!(reason(&bodies[0]), Some(pb::UnsubscribedReason::Overrun));
    assert!(sync.publish(&add(&mut daemon, "d")).clients.is_empty(), "no subscriber left");
    let reply = sync.subscribe_document(1, &daemon, Some(0)).unwrap();
    assert!(reply.snapshot);
    assert_eq!(reply.seq, 4);
}

#[test]
fn a_delta_that_cannot_be_published_sends_its_subscribers_to_a_new_snapshot() {
    let mut daemon = document();
    let mut sync = SyncService::new(SyncLimits::default());
    sync.subscribe_document(1, &daemon, None).unwrap();
    drain(&mut sync, 1);
    let _skipped = add(&mut daemon, "lost");
    let published = sync.publish(&add(&mut daemon, "out of sequence"));
    assert!(matches!(published.dropped, Some(SyncError::OutOfSequence { .. })));
    assert_eq!(published.clients, [1]);
    let bodies = drain(&mut sync, 1);
    assert_eq!(
        bodies.iter().map(reason).collect::<Vec<_>>(),
        [Some(pb::UnsubscribedReason::Overrun)]
    );
    assert_eq!(sync.published_seq(daemon.id()), None, "the publisher is gone");
    let again = sync.subscribe_document(1, &daemon, Some(0)).unwrap();
    assert_eq!(again, pb::DocumentSubscribed { snapshot: true, seq: 2 }, "a new snapshot");
}

#[test]
fn a_reconnecting_client_resumes_from_a_document_without_subscribers() {
    let mut daemon = document();
    let mut sync = SyncService::new(SyncLimits::default());
    sync.subscribe_document(1, &daemon, None).unwrap();
    drain(&mut sync, 1);
    assert!(sync.client_left(1).is_empty());
    assert!(sync.publish(&add(&mut daemon, "while away")).dropped.is_none());
    let reply = sync.subscribe_document(2, &daemon, Some(0)).unwrap();
    assert_eq!(reply, pb::DocumentSubscribed { snapshot: false, seq: 0 });
    assert_eq!(drain(&mut sync, 2).iter().map(kind).collect::<Vec<_>>(), ["delta"]);
}

#[test]
fn documents_without_subscribers_are_forgotten_beyond_the_limit() {
    let limits = SyncLimits { idle_documents: 2, ..SyncLimits::default() };
    let mut sync = SyncService::new(limits);
    let documents: Vec<Document> = (0..4).map(|_| document()).collect();
    for doc in &documents {
        sync.subscribe_document(1, doc, None).unwrap();
    }
    drain(&mut sync, 1);
    sync.client_left(1);
    let kept: Vec<bool> = documents.iter().map(|d| sync.published_seq(d.id()).is_some()).collect();
    assert_eq!(kept, [false, false, true, true]);
}

#[test]
fn a_deleted_document_and_an_ended_run_end_their_subscriptions() {
    let mut daemon = document();
    let mut sync = SyncService::new(SyncLimits::default());
    let run = RunId::new();
    sync.subscribe_document(1, &daemon, None).unwrap();
    sync.subscribe_screen(1, run);
    sync.subscribe_screen(2, run);
    drain(&mut sync, 1);
    assert_eq!(sync.run_ended(run), [1, 2]);
    assert_eq!(sync.document_deleted(daemon.id()), [1]);
    let bodies = drain(&mut sync, 1);
    let reasons: Vec<_> = bodies.iter().map(reason).collect();
    assert_eq!(
        reasons,
        [Some(pb::UnsubscribedReason::Finished), Some(pb::UnsubscribedReason::Deleted)]
    );
    assert!(sync.publish(&add(&mut daemon, "x")).clients.is_empty());
    assert_eq!(sync.watched_runs().count(), 0);
}

#[test]
fn the_host_watches_a_run_while_at_least_one_client_does() {
    let mut sync = SyncService::new(SyncLimits::default());
    let run = RunId::new();
    assert!(sync.subscribe_screen(1, run), "first watcher");
    assert!(!sync.subscribe_screen(2, run));
    assert!(!sync.subscribe_screen(1, run), "watching again");
    assert!(!sync.unsubscribe_screen(1, run));
    assert!(!sync.unsubscribe_screen(1, run), "not watching");
    assert!(sync.is_watched(run));
    assert_eq!(sync.client_left(2), [run], "the last watcher left");
    assert_eq!(sync.watched_runs().count(), 0);
    assert!(!sync.is_watched(run));
    assert!(sync.screen_update(&reset(run, &[])).unwrap().is_empty(), "nobody watches");
    assert!(sync.subscribe_screen(3, run));
    assert!(sync.unsubscribe_screen(3, run));
}

#[test]
fn a_screen_reaches_every_watcher_and_an_invalid_update_is_reported() {
    let mut sync = SyncService::new(SyncLimits::default());
    let run = RunId::new();
    sync.subscribe_screen(1, run);
    sync.subscribe_screen(2, run);
    assert_eq!(sync.screen_update(&reset(run, &[(0, "hello")])).unwrap(), [1, 2]);
    assert_eq!(sync.screen(run).map(|s| s.rows()[0].text.text()), Some("hello"));
    for client in [1, 2] {
        let bodies = drain(&mut sync, client);
        assert!(matches!(&bodies[..], [StreamBody::Screen(update)] if update.reset));
    }
    let mut bad = reset(run, &[]);
    bad.reset = false;
    bad.cursor.row = 99;
    assert!(matches!(sync.screen_update(&bad), Err(SyncError::Screen { .. })));
    assert!(sync.screen(run).is_none());
}

#[test]
fn a_client_without_subscriptions_gets_nothing() {
    let mut sync = SyncService::<u32>::new(SyncLimits::default());
    assert!(sync.next(9).is_none());
    assert!(sync.client_left(9).is_empty());
    assert!(!sync.unsubscribe_document(9, DocumentId::new()));
    assert!(!sync.unsubscribe_kernel_sessions(9));
}
