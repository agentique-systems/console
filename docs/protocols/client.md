# Client protocol (client ↔ daemon)

Spec §7. Authoritative schema: `crates/console-protocol/proto/console/client/v1/client.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::client` and `console_protocol::common`. Contract version C-2.0, protocol
version **2.0**.

## Transport and framing

- One user-private, peer-authenticated local endpoint per release channel (spec §7.1; the
  native transports are in `console-platform`).
- Frames: 4-byte big-endian length, then one protobuf message (`FrameCodec`). At most
  **1 MiB** per frame (`common::MAX_FRAME_LEN`); stream messages target **64 KiB**
  (`common::STREAM_TARGET_LEN`) and are split by their producers.
- Client → daemon frames are `ClientMessage`, daemon → client frames are `ServerMessage`.
- **Every answer and stream message fits one frame.** Lists are paged, and every record is
  bounded (`console_domain::limits`) so that the largest one fits: cell text and draft
  256 KiB each and at most 10,000 runs per cell, at most 256 panes per view nested at most 24
  splits deep (a view is then about 25 KiB), pane drafts 256 KiB each in their own record, 16
  roots and 256 views per workspace, paths 32 KiB, launch specs 128 KiB, line segments 16 KiB.

## Handshake

The first frame is `ClientMessage.hello`: supported versions (one per major, highest minor),
client kind (`gui`, `cli`, `crop`), client version, capabilities. The daemon answers
`hello_ack` (negotiated version, daemon version, channel, **daemon instance ID**: 16 random
bytes per daemon process) or `error` `INCOMPATIBLE_VERSION` carrying what it speaks, and closes.
Same major is compatible; minors only add. A different instance ID on reconnect voids every
sequence number the client holds.

The handshake and error messages keep the field numbers of the earlier `console.v1` protocol
(major 1), so a mismatch with it is always reported as `INCOMPATIBLE_VERSION`.

## Requests

Every request has a non-zero `request_id` and gets exactly one answer with that ID: the reply
named next to it in `client.proto`, or `error`. Mutating requests carry a 16-byte
`operation_id` and are applied at most once within 5 minutes, across reconnects; the others
carry none (`client::check_request`, `client::expected_reply`).

| Family (spec §7.3) | Requests |
|---|---|
| Queries | `list_workspaces`, `list_views`, `list_surfaces`, `list_kernel_sessions`, `list_profiles` (paged), `get_pane_draft` |
| Workspace and layout | `create/rename/delete_workspace`, `create/rename/close/reopen_view`, `apply_layout`, `set_pane_state`, `create/rename/delete_surface` |
| Document | `insert_cell`, `edit_cell`, `move_cell`, `delete_cell`, `submit_command`, `run_cell`, `interrupt_run`, `cancel_run`, `clear_output` |
| Kernel | `start_kernel`, `restart_kernel`, `end_kernel`, `resize` (with `claim_authority`) |
| Input | `input`: key, text, paste part, mouse, focus events for one running run |
| Subscriptions | `subscribe/unsubscribe_document`, `_screen`, `_kernel_sessions` |
| Fetches | `fetch_output` |
| Daemon control (spec §6.1, F-044) | `daemon_status`, `stop_daemon` |

**Paging.** A list request carries `after` (the ID of the last item already received; empty
from the start) and `limit` (0: the daemon's choice). Items come in ID order; the daemon ends
a page early so that it fits a frame, never with no item while items remain, and sets `more`
when items remain (`client::take_page`).

**Revisions.** Edits carry the revision they were based on: a cell's revision for document
edits, the view's for layout transactions (`apply_layout` replaces the whole tree, in
canonical form), the workspace's or surface's for renames and deletes. A stale one is
`STALE_REVISION`. Before `apply_layout` a client checks the layout with
`client::apply_layout_request` (canonical form, at most 256 panes, splits nested at most 24
deep): a deeper tree would not even decode. **Pane state** is outside the view's revision:
`set_pane_state` (last writer wins, reply `done`) records the scroll anchor and follow mode
and, when given, the pane's input draft, and never makes a layout transaction stale. Views
carry only scroll anchors and follow modes; a pane's draft is a separate record of up to
256 KiB, keyed by pane ID and read with `get_pane_draft`. A layout transaction keeps the
scroll anchor and follow mode of every pane whose ID and surface survive. A draft is deleted
only when no view, open or closed, holds its pane any more (`workspace::orphaned_panes`): to
move a pane to another view with its draft, add it to the target view first, then remove it
from the source. `close_view` keeps its panes and drafts, and `reopen_view` (the undo of a
close) finds them as they were.

**Runs per cell.** A command cell lists at most 10,000 runs; running a full cell again is
answered `QUOTA_EXCEEDED` (spec §3.6 sets no maximum; the bound keeps a cell within a frame).

**Lifecycle rules** (spec §3.10): `close_view` and `delete_workspace` end only the kernels
listed in `end_kernels`, and only those of surfaces shown nowhere else (`PERMISSION_DENIED`
otherwise); `delete_surface` needs its kernel ended or named. Nothing ends a kernel because a
connection closed.

**Daemon control.** `daemon_status` answers the daemon version, channel, instance ID, uptime,
connected clients, and live kernel sessions. `stop_daemon` is refused with `BUSY` while kernel
sessions are live unless `force` is set; with `force` the reply lists the kernel sessions that
end, and the daemon then ends them and exits. The daemon never ends a kernel without that
explicit choice.

**Paste.** A paste larger than one frame is sent as several `paste` parts in order, the first
with `first`, the last with `last` (a paste that fits is one part with both). The daemon keeps
one paste open per kernel session (`console_domain::input::PasteOrder`): while it is open,
other input to the session is answered `BUSY`; a part that does not continue it (another
client, `first` while open, a later part while none is open) is answered `UNSUPPORTED`; when
the pasting client disconnects, the run ends, or the paste has seen no part for 5 s
*(tunable)*, the daemon sends the empty `last` part itself.
The session host sanitizes the parts as one text and writes one bracketed-paste start and end
around the whole paste (spec §4.6, §12.2).

## Errors

Exactly the codes of spec §7.3: `STALE_REVISION`, `NOT_FOUND`, `PERMISSION_DENIED`,
`QUOTA_EXCEEDED` (a bound would be exceeded), `UNSUPPORTED` (also for a malformed request),
`INCOMPATIBLE_VERSION`, `BUSY` (the target's state does not allow it), `INTERNAL`. Messages
never contain terminal output, command text, or secrets.

## Synchronization (spec §7.4)

Three kinds of data, one mechanism each. No message lays text out for a client's width.

1. **Document metadata.** `subscribe_document` (optionally `resume_after` a sequence number)
   answers `document_subscribed`. Then either `snapshot_page` frames (pages from 0, `more` on
   all but the last) followed by deltas, or just the deltas after `resume_after`. Each
   `delta` has the next per-document sequence number (+1, no gaps) and an ordered list of
   changes: cell inserted / updated / moved / deleted, run updated / removed. Applying them to
   a snapshot with `console_domain::document::Document::apply` reproduces the daemon's
   document. Run metadata carries the output size: line segments, bytes, longest logical line
   in cells, and the first line still kept.
2. **Output lines.** `fetch_output` by `(source, first_line, max_lines)`, where the source is a
   run, or the cell holding background or startup output. Lines are immutable (text, style
   runs by byte length, OSC 8 link annotations, width in cells) and may be cached forever by
   `(source, index)`. Lines are never pushed. **Line indexes count segments:** a logical line
   longer than 16 KiB is carried as several lines, each but the last with `continues`; a
   client joins them for wrapping, copy, and search.
3. **Live screens.** `subscribe_screen(run)`; the daemon sends a `screen` update with `reset`
   (blank screen of the terminal size, then rows), then updates with changed rows, cursor,
   modes (reverse video, mouse tracking, bracketed paste), alternate-screen flag, and title
   and working directory when they change. Slow clients get coalesced updates. Updates are
   validated on receipt: rows and cursor within the screen, title at most 1,024 characters
   without control characters (spec §12.2), valid paths.

After `subscribe_kernel_sessions` the daemon sends `kernel_session_changed` for every kernel
session it holds, one per frame, then one for each change. `unsubscribed` tells a client that
the daemon ended a subscription (deleted, run finished, or the client fell behind its bounded
queue: subscribe again).

## Not in this version

Additive later (new minor): completion and history queries (§4.8, after Spike K), search
(§3.8), activity and notifications (§3.11), rich output and assets (§9), agents (§11).
