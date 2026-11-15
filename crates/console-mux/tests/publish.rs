//! The document publisher through its public interface, driven the way the session worker
//! drives it: a real session engine, one subscriber, the messages in the order they would go
//! on the wire (spec §6.5; contract C-1.2; WP M1-18).

use console_blocks::BlockHistory;
use console_blocks::engine::{EngineConfig, RejectAll, SessionEngine};
use console_domain::{BlockId, DocumentId, ExecEnv, ResourceId, Timestamp};
use console_mux::publish::{
    EngineSource, Outbound, PublishError, Publisher, PublisherLimits, SubscriberId,
};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;
use console_protocol::pb::server_frame::Body;
use console_terminal::AlacrittyScreen;

type Engine = SessionEngine<AlacrittyScreen, BlockHistory>;

const NOW: Timestamp = Timestamp(1_000);
const CLIENT: SubscriberId = SubscriberId(7);

struct Session {
    engine: Engine,
    env: ExecEnv,
    publisher: Publisher,
    out: Vec<Outbound>,
}

impl Session {
    fn new() -> Self {
        let document = DocumentId::new();
        let config = EngineConfig { cols: 40, rows: 6, ..EngineConfig::default() };
        let engine =
            Engine::new(ResourceId::new(), document, config, Box::new(RejectAll), BlockId::new)
                .expect("a screen");
        Self {
            engine,
            env: ExecEnv::Host,
            publisher: Publisher::new(document, PublisherLimits::default()),
            out: Vec::new(),
        }
    }

    /// What the worker does with PTY output: feed the engine, then tell the publisher.
    fn feed(&mut self, bytes: &str) {
        let mut rest = bytes.as_bytes();
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        while !rest.is_empty() {
            let used = self.engine.feed(rest, NOW, &mut events, &mut replies);
            rest = &rest[used..];
            let mut source = EngineSource::new(&mut self.engine, &self.env);
            self.publisher.on_engine_events(&mut source, &events, NOW, &mut self.out);
            events.clear();
        }
    }

    fn document_id(&self) -> Vec<u8> {
        self.publisher.document().to_bytes().to_vec()
    }

    /// What the transport does: takes the messages in order and reports its queue.
    fn sent(&mut self) -> Vec<Outbound> {
        let sent = std::mem::take(&mut self.out);
        self.publisher.set_backlog(CLIENT, 0);
        sent
    }
}

fn marker(body: &str) -> String {
    format!("\x1b]133;{body}\x07")
}

#[test]
fn a_session_reaches_a_subscriber_as_a_snapshot_deltas_and_rows_on_request() {
    let mut session = Session::new();
    session.feed(&[&marker("A"), "$ ", &marker("B"), "ls\r\n", &marker("C")].concat());
    session.feed("first.txt\r\n");
    assert!(session.sent().is_empty(), "nobody is subscribed");

    // Subscribe: one page with the three blocks (prompt, command, output).
    let request = pb::DocumentSubscribeRequest {
        document_id: session.document_id(),
        last_seq: 0,
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 8,
            ..Default::default()
        }),
        cols: 40,
        force_snapshot: false,
        layout_cols: 0,
    };
    {
        let mut source = EngineSource::new(&mut session.engine, &session.env);
        session
            .publisher
            .subscribe(&mut source, CLIENT, 11, &request, NOW, &mut session.out)
            .expect("a valid request");
    }
    let sent = session.sent();
    let [
        Outbound::Reply { subscriber: CLIENT, request_id: 11, body: Body::DocumentSubscribe(page) },
    ] = sent.as_slice()
    else {
        panic!("{sent:?}");
    };
    assert!(page.snapshot && !page.more);
    assert_eq!((page.page, page.total_blocks, page.blocks.len()), (0, 3, 3));
    let resume_seq = page.resume_seq;
    let output = page.blocks[2].clone();
    assert_eq!(output.kind, "console.terminal_output");
    assert_eq!(output.lifecycle, pb::BlockLifecycle::Active as i32);
    assert!(output.cursor.is_some(), "the active block holds the cursor");
    assert!(page.blocks[..2].iter().all(|block| block.cursor.is_none()));
    assert_eq!(session.publisher.next_deadline(), None, "nothing is due");

    // More output: the next sequence number, with the changed rows of the block.
    session.feed("second.txt\r\n");
    let sent = session.sent();
    let [Outbound::Stream { subscriber: CLIENT, body: Body::DocumentDelta(delta) }] =
        sent.as_slice()
    else {
        panic!("{sent:?}");
    };
    assert_eq!(delta.seq, resume_seq + 1);
    assert_eq!(delta.document_id, session.document_id());
    let [pb::DocumentOp { op: Some(Op::Rows(rows)) }] = delta.ops.as_slice() else {
        panic!("{delta:?}");
    };
    assert_eq!(rows.block_id, output.block_id);
    assert_eq!(rows.base_revision, output.revision);
    assert!(rows.revision > output.revision);
    // The engine's hint covers the rows that are still on the screen: all three.
    let texts: Vec<&str> = rows.rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(
        (rows.first_row, texts.as_slice(), rows.row_count),
        (0, &["first.txt", "second.txt", ""][..], 3)
    );
    assert_eq!(rows.cursor.as_ref().map(|cursor| (cursor.row, cursor.col)), Some((2, 0)));

    // Rows on request, at the revision the delta brought.
    let fetch = pb::BlockRowsRequest {
        document_id: session.document_id(),
        block_id: output.block_id.clone(),
        first_row: 0,
        max_rows: 10,
        cols: 40,
    };
    {
        let mut source = EngineSource::new(&mut session.engine, &session.env);
        session
            .publisher
            .fetch_rows(&mut source, CLIENT, 12, &fetch, NOW, &mut session.out)
            .expect("a valid request");
    }
    let sent = session.sent();
    let [Outbound::Reply { request_id: 12, body: Body::BlockRows(response), .. }] = sent.as_slice()
    else {
        panic!("{sent:?}");
    };
    assert_eq!((response.revision, response.row_count, response.first_row), (rows.revision, 3, 0));
    let texts: Vec<&str> = response.rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, ["first.txt", "second.txt", ""]);

    // A request that is refused becomes an error frame for the same request id.
    let wrong = pb::BlockRowsRequest { document_id: vec![1, 2, 3], ..fetch };
    let mut source = EngineSource::new(&mut session.engine, &session.env);
    let refused =
        session.publisher.fetch_rows(&mut source, CLIENT, 13, &wrong, NOW, &mut session.out);
    assert_eq!(refused, Err(PublishError::WrongDocument));
    let Outbound::Reply { request_id: 13, body: Body::Error(error), .. } =
        PublishError::WrongDocument.reply(CLIENT, 13)
    else {
        panic!("an error frame");
    };
    assert_eq!(error.code, pb::ErrorCode::InvalidRequest as i32);
    assert!(session.out.is_empty());

    // The command ends: the block closes, and its metadata follows its rows.
    session.feed(&marker("D;0"));
    let sent = session.sent();
    let ops: Vec<&Op> = sent
        .iter()
        .filter_map(|message| match message.body() {
            Body::DocumentDelta(delta) => Some(delta.ops.iter().filter_map(|op| op.op.as_ref())),
            _ => None,
        })
        .flatten()
        .collect();
    let closed = ops.iter().find_map(|op| match op {
        Op::BlockChanged(info) if info.block_id == output.block_id => Some(info),
        _ => None,
    });
    let closed = closed.expect("the output block is announced as closed");
    assert_eq!(closed.lifecycle, pb::BlockLifecycle::Finished as i32);
    assert_eq!((closed.row_count, closed.line_count), (2, 2));
    assert!(closed.cursor.is_none());
    session.publisher.unsubscribe(CLIENT, &mut session.out);
    assert_eq!(session.publisher.subscriber_count(), 0);
}
