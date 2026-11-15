//! Contract C-1.4 and the three requests of the session view (WP M1-20), through the public
//! API alone: what `console_ui::session` can build on.
//!
//! - A finished command's rows arrive with the delta that closes it, at the view's width,
//!   and no frame shows the block blank (`RowsDelta.cols`).
//! - A reconnect says which width the kept row counts are for (`layout_cols`).
//! - A window response's width and window become the view's own.
//! - A header without rows has a height from the first frame (`set_default_chrome`).
//! - The alt screen has a revision; the user collapses a block below the limit.

use std::time::Duration;

use console_domain::{BlockId, BlockKind, DocumentId};
use console_protocol::pb;
use console_render::LayoutKey;
use console_render::document::{DocumentView, Request, ViewLimits};
use pb::document_op::Op;

const T0: Duration = Duration::ZERO;
const ROW: u64 = 20;
const COLS: u32 = 100;

fn id_bytes(n: u64) -> Vec<u8> {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70; // UUID version 7
    bytes[8..].copy_from_slice(&n.to_be_bytes());
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    bytes.to_vec()
}

fn block_id(n: u64) -> BlockId {
    BlockId::from_bytes(&id_bytes(n)).expect("a well-formed UUIDv7")
}

fn info(n: u64, kind: BlockKind, lifecycle: pb::BlockLifecycle, rows: u64) -> pb::BlockInfo {
    pb::BlockInfo {
        block_id: id_bytes(n),
        parent_id: Vec::new(),
        kind: kind.id().to_owned(),
        schema_version: 1,
        trust: pb::Trust::Verified as i32,
        lifecycle: lifecycle as i32,
        created_ms: n,
        updated_ms: n,
        revision: 1,
        line_count: rows,
        row_count: rows,
        command: (kind == BlockKind::Command).then(|| pb::CommandMeta {
            command: Some("cargo test".to_owned()),
            ..Default::default()
        }),
        cursor: None,
        fallback_text: None,
    }
}

fn output(n: u64, lifecycle: pb::BlockLifecycle, rows: u64) -> pb::BlockInfo {
    info(n, BlockKind::TerminalOutput, lifecycle, rows)
}

fn rows(texts: std::ops::Range<u64>, tag: &str) -> Vec<pb::Row> {
    texts
        .map(|n| pb::Row { text: format!("{tag}{n}"), runs: Vec::new(), soft_wrapped: false })
        .collect()
}

/// A view of 100 columns and ten rows, subscribed by a snapshot of `blocks`.
fn subscribed(blocks: Vec<pb::BlockInfo>) -> DocumentView {
    let document = DocumentId::from_bytes(&id_bytes(u64::MAX)).expect("a well-formed UUIDv7");
    let key = LayoutKey { width_cols: COLS, metrics: 1 };
    let mut view = DocumentView::new(document, COLS, ROW, key, ViewLimits::default());
    view.set_viewport_height(10 * ROW);
    let requests = view.frame(T0, 0).requests;
    assert!(matches!(requests.as_slice(), [Request::Subscribe(_)]));
    view.apply_subscribe(&pb::DocumentSubscribeResponse {
        snapshot: true,
        resume_seq: 0,
        total_blocks: blocks.len() as u64,
        blocks,
        more: false,
        alt_screen: None,
        page: 0,
    })
    .expect("a valid snapshot");
    view
}

fn delta(view: &DocumentView, ops: Vec<Op>) -> pb::DocumentDelta {
    pb::DocumentDelta {
        document_id: view.document().to_bytes().to_vec(),
        seq: view.last_seq() + 1,
        ops: ops.into_iter().map(|op| pb::DocumentOp { op: Some(op) }).collect(),
    }
}

fn rows_op(n: u64, cols: u32, revisions: (u64, u64), first_row: u64, rows: Vec<pb::Row>) -> Op {
    Op::Rows(pb::RowsDelta {
        block_id: id_bytes(n),
        revision: revisions.1,
        first_row,
        row_count: first_row + rows.len() as u64,
        rows,
        cursor: None,
        base_revision: revisions.0,
        cols,
    })
}

/// The row requests of a frame.
fn fetches(view: &mut DocumentView) -> Vec<pb::BlockRowsRequest> {
    let requests = view.frame(T0, 0).requests;
    requests
        .into_iter()
        .filter_map(|request| match request {
            Request::FetchRows(fetch) => Some(fetch),
            _ => None,
        })
        .collect()
}

#[test]
fn a_finished_commands_rows_come_with_the_delta_that_closes_it() {
    use pb::BlockLifecycle::{Active, Finished};
    let mut view = subscribed(vec![output(1, Active, 0)]);
    // Output at the PTY's width.
    let written = rows_op(1, 0, (1, 2), 0, rows(0..3, "pty"));
    view.apply_delta(&delta(&view, vec![written])).unwrap();
    assert_eq!(view.frame(T0, 0).visible[0].loaded.len(), 3);

    // The command ends. The block is laid out for the view's 100 columns (four rows there)
    // and the rows come with the change, stamped with that width.
    let finished = pb::BlockInfo { revision: 3, ..output(1, Finished, 4) };
    let pushed = rows_op(1, COLS, (3, 3), 0, rows(0..4, "wrapped"));
    view.apply_delta(&delta(&view, vec![Op::BlockChanged(finished), pushed])).unwrap();
    // The very next frame has every row of the finished block: nothing blank, nothing to ask.
    let plan = view.frame(T0, 0);
    let texts: Vec<&str> =
        plan.visible[0].loaded.iter().map(|(_, row)| row.text.as_str()).collect();
    assert_eq!(texts, ["wrapped0", "wrapped1", "wrapped2", "wrapped3"]);
    assert!(plan.requests.is_empty(), "{:?}", plan.requests);
    assert_eq!(view.stats().discarded_row_deltas, 0);

    // The same for a view of another width: the rows are not shown, they are asked for.
    let mut narrow = subscribed(vec![output(1, Active, 0)]);
    narrow.set_layout(60, ROW, LayoutKey { width_cols: 60, metrics: 1 });
    let finished = pb::BlockInfo { revision: 3, ..output(1, Finished, 4) };
    let pushed = rows_op(1, COLS, (3, 3), 0, rows(0..4, "wrapped"));
    narrow.apply_delta(&delta(&narrow, vec![Op::BlockChanged(finished), pushed])).unwrap();
    assert_eq!(narrow.row(block_id(1), 0), None);
    assert_eq!(narrow.stats().discarded_row_deltas, 1);
    let asked = fetches(&mut narrow);
    assert_eq!((asked.len(), asked[0].cols), (1, 60));
}

#[test]
fn a_reconnect_says_which_width_the_kept_counts_are_for() {
    use pb::BlockLifecycle::{Active, Finished};
    let mut view = subscribed(vec![output(1, Finished, 5), output(2, Active, 1)]);
    assert_eq!(view.layout_cols(), COLS);
    view.connection_reset();
    let requests = view.frame(T0, 0).requests;
    let [Request::Subscribe(request)] = requests.as_slice() else {
        panic!("expected a subscribe request");
    };
    // `layout_cols == cols`: the daemon replays without announcing the closed blocks again.
    assert_eq!((request.cols, request.layout_cols), (COLS, COLS));

    // After a width change the counts are the old width's.
    view.set_layout(80, ROW, LayoutKey { width_cols: 80, metrics: 1 });
    assert_eq!((view.subscribe_request().cols, view.subscribe_request().layout_cols), (80, 0));
}

#[test]
fn the_window_and_the_width_in_effect_become_the_views_own() {
    use pb::BlockLifecycle::Finished;
    let mut view = subscribed((0..50).map(|n| output(n, Finished, 5)).collect());
    view.set_layout(900, ROW, LayoutKey { width_cols: 900, metrics: 1 });
    let requests = view.frame(T0, 0).requests;
    let Some(Request::SetWindow(request)) =
        requests.iter().find(|request| matches!(request, Request::SetWindow(_)))
    else {
        panic!("expected a window request");
    };
    assert_eq!(request.cols, 900);
    // The daemon gives 500 columns and the newest four blocks.
    let window = pb::ViewportWindow { follow_tail: true, tail_blocks: 4, ..Default::default() };
    let response = pb::DocumentSetWindowResponse { window: Some(window.clone()), cols: 500 };
    view.apply_window_response(request, &response).unwrap();
    assert_eq!(view.cols(), 500);
    assert_eq!(view.subscribe_request().window, Some(window));
    // It asks for rows at 500 columns and for no window again.
    for _ in 0..10 {
        for request in view.frame(T0, 0).requests {
            match request {
                Request::FetchRows(fetch) => assert_eq!(fetch.cols, 500),
                other => panic!("asked again: {other:?}"),
            }
        }
    }
}

#[test]
fn a_command_without_output_has_a_header_to_lay_out() {
    use pb::BlockLifecycle::{Active, Finished};
    let mut view = subscribed(vec![output(1, Finished, 2)]);
    // What `console_ui::session` measures once per layout: an ordinary command header, and
    // what the collapsed-rows notice adds.
    let (header, notice) = (48, 6);
    view.set_default_chrome(move |block, collapsed| {
        let header = if block.kind == Some(BlockKind::Command) { header } else { 0 };
        header + if collapsed { notice } else { 0 }
    });
    // A command starts: a header and no rows.
    let command = info(2, BlockKind::Command, Active, 0);
    let opened =
        Op::BlockOpened(pb::BlockOpened { block: Some(command), after_block: id_bytes(1) });
    view.apply_delta(&delta(&view, vec![opened])).unwrap();
    // The first frame after the delta plans it, at the estimate, to be measured.
    let plan = view.frame(T0, 0);
    let shown = plan.visible.iter().find(|shown| shown.block.id == block_id(2)).unwrap();
    assert_eq!((shown.height, shown.measured, shown.top), (48, false, 2 * ROW));
    assert!(view.set_measured(block_id(2), 1, 52));
    assert_eq!(view.index().height_of(block_id(2)), Some((52, true)));
}

#[test]
fn the_alt_screen_has_a_revision_and_the_user_collapses_any_long_enough_block() {
    use pb::BlockLifecycle::Finished;
    let mut view = subscribed(vec![output(1, Finished, 300)]);
    let screen = |text: &str| {
        Op::AltScreen(pb::AltScreenDelta {
            active: true,
            cols: 80,
            rows: 2,
            first_row: 0,
            changed_rows: vec![pb::Row { text: text.to_owned(), ..Default::default() }],
            cursor: None,
        })
    };
    view.apply_delta(&delta(&view, vec![screen("vim")])).unwrap();
    let first = view.alt_screen().unwrap().revision;
    view.apply_delta(&delta(&view, vec![screen("vim")])).unwrap();
    assert_eq!(view.frame(T0, 0).alt_screen.unwrap().revision, first, "nothing changed");
    view.apply_delta(&delta(&view, vec![screen("vim: saved")])).unwrap();
    assert!(view.alt_screen().unwrap().revision > first);
    view.apply_delta(&delta(&view, vec![Op::AltScreen(pb::AltScreenDelta::default())])).unwrap();

    // 300 rows are below the limit of 5,000; the user collapses the block all the same.
    view.scroll_to_offset(0);
    let plan = view.frame(T0, 0);
    assert_eq!((plan.visible[0].hidden.clone(), plan.visible[0].collapsible), (None, true));
    assert!(view.set_collapsed(block_id(1), Some(true)));
    let plan = view.frame(T0, 0);
    assert_eq!(plan.visible[0].hidden, Some(50..250));
    assert!(view.set_collapsed(block_id(1), None));
    assert_eq!(view.hidden_rows(block_id(1)), None);
}
