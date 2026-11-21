# Client protocol (client ↔ daemon)

Spec §7. Authoritative schema: `crates/console-protocol/proto/console/client/v1/client.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::client` and `console_protocol::common`. Contract version C-2.2, protocol
version **2.2** (a daemon of this build also serves 2.0 and 2.1 clients; see "Versions").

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
  roots and 256 views per workspace, paths 32 KiB, launch specs 128 KiB, line segments 16 KiB,
  completion items 4 KiB of text and of display text and 1 KiB of description (a reply is cut
  to three quarters of a frame), history entries one command and one path, search texts 4 KiB,
  search pages 4,096 matches of under 100 bytes each, OSC 52 clipboard texts 768 KiB.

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
named next to it in `client.proto`, or `error`. Mutating requests carry an operation ID and
are applied at most once within 5 minutes, across reconnects; the others carry none
(`client::check_request`, `client::expected_reply`).

| Family (spec §7.3) | Requests |
|---|---|
| Queries | `list_workspaces`, `list_views`, `list_surfaces`, `list_kernel_sessions`, `list_profiles` (paged), `get_pane_draft`, `search` (paged; 2.2) |
| Workspace and layout | `create/rename/delete_workspace`, `create/rename/close/reopen_view`, `apply_layout`, `set_pane_state`, `create/rename/delete_surface` |
| Document | `insert_cell`, `edit_cell`, `move_cell`, `delete_cell`, `submit_command`, `run_cell`, `interrupt_run`, `cancel_run`, `clear_output` |
| Kernel | `start_kernel`, `restart_kernel`, `end_kernel`, `resize` (with `claim_authority`) |
| Input | `input`: key, text, paste part, mouse, focus events for one running run (2.2: modifier and media keys) |
| Input editor (spec §3.3, §4.8; 2.1) | `complete`, `query_history` (paged) |
| Clipboard (spec §12.2; 2.2) | `decide_clipboard`; the stream messages `clipboard_request`, `clipboard_settled` |
| Subscriptions | `subscribe/unsubscribe_document`, `_screen`, `_kernel_sessions` |
| Fetches | `fetch_output` |
| Daemon control (spec §6.1, F-044) | `daemon_status`, `stop_daemon` |

**Operation IDs** (spec §7.5, `client::OperationKey`). A mutating request carries a 16-byte
`operation_id`; the daemon remembers its first answer and answers a repeat with it. The window
of 5 minutes has a **margin** of 30 seconds on both sides (`client::IDEMPOTENCY_MARGIN`): the
daemon remembers for 5 minutes and 30 seconds, and a client repeats a request only while it is
younger than 4 minutes and 30 seconds, so a repeat sent just inside the window and delivered
late is never carried out again.

The daemon also stores a plain operation ID with its answer, in the transaction of the change
(ADR-112), so a daemon started after a crash answers a repeat as the one before did. A `BUSY`
answer under a plain operation ID is not remembered: it says only that the target's state did
not allow the request, nothing was carried out, and a repeat with the same ID is carried out
once the state allows it. Sequenced streams (below) are unchanged: every answer, `BUSY` too, is
remembered and moves the stream's counter on. One such
answer can name something that was never stored: `restart_kernel` answers at once with the new
kernel session, which is stored only once the old one has ended, and a crash before that drops
the restart. A client that does not see that kernel session appear (`list_kernel_sessions`, the
surface's kernel) restarts again with a new operation ID.

Since 2.1 the high-rate requests `input`, `resize`, and
`set_pane_state` may instead carry a **sequenced ID** of 24 bytes: a 16-byte stream ID and a
counter (big-endian) that grows by exactly one per request of the stream
(`client::SequencedId`). The daemon remembers per stream only the highest counter carried out,
its answer, and its kind, for the window after it was carried out (`consoled::ops`):

| Counter of a request | The daemon |
|---|---|
| on a stream it does not hold (new, or unused for the window): any, from 1 | carries it out |
| the next one | carries it out |
| the last one carried out, same kind of request | answers again with the remembered answer |
| the last one, another kind; a lower one; or one that skips a counter | `UNSUPPORTED`, nothing carried out |

So a client sends the requests of a stream in counter order, and a client that repeats requests
after a lost connection keeps at most one of a stream unanswered (it may use several streams)
and repeats it before the next. After a refused skipped counter it starts a new stream. Memory
is per stream: steady typing never meets `QUOTA_EXCEEDED` (a new stream can, like a new
operation ID: 4,096 streams, a quarter per connection).

**A stream belongs to one daemon process** (one `daemon_instance_id`, spec §7.2): the daemon
keeps streams in memory only and never persists them, whatever it does with plain operation
IDs. After a reconnect to another daemon instance a client never repeats an unanswered
sequenced request (it may or may not have been typed), and the requests that follow go on a
new stream. `console-client` numbers these requests on a stream of each connection
(`Client::request`), or on an `OperationStream` for requests it repeats (`Client::perform`,
which refuses a sequenced operation for another daemon instance on its own, apart from the rule
for plain IDs); to a 2.0 daemon it sends a plain ID derived from the stream and counter
instead.

**Completion** (spec §3.3, §4.8; 2.1). `complete(surface, before, after, deadline_ms)` answers
`completions`: items in the order to show them, each with the text it inserts, the bytes it
replaces before and after the cursor (so items of different sources share one list), an
optional display text and one-line description, a kind (command, parameter, value, file,
directory, variable, member, type, keyword, command line, or unspecified; a kind of a later
minor reads as unspecified), and its source (kernel, history, path); `truncated` when items
were left out (at most 4,096 and one frame); and whether the kernel contributed (`kernel`:
answered, busy, timed out, unavailable). Not mutating. The text is given around the cursor, not
as an index, because each side counts positions in its own units
(`console_domain::completion`).

*Who waits for whom.* The daemon always answers within the deadline: 150 ms by default
*(tunable)*, at most 1,000 ms whatever the client asks (`client::completion_deadline`). It asks
the kernel (host protocol 1.1 `complete`) only for a live Full-level kernel; the session host
passes the question on only while the kernel is idle with no completion outstanding and
otherwise answers `busy` at once (spec §4.8: never while a run is in progress). When the kernel
has not answered by the deadline, the daemon answers with Console's own history and path
completions (`timed_out`) and drops the late answer by its request number. Console's own
completions are bound by the same deadline: what they found when it passes is the answer
(`truncated` when cut short), so a slow directory does not delay it either. The kernel cannot
be stopped in its completion code by waiting, so a run submitted meanwhile waits in the session
host until the kernel has answered, then runs: the UI never waits for a slow completion, and no
run is dropped, reordered, or run twice. **`interrupt_run` on such a held run** is the way out
of a completion that never ends: the host interrupts the kernel's completion (Ctrl-C), and the
run ends `INTERRUPTED` without starting (it was never given to the kernel). PowerShell cannot
stop a running completion: there it runs to its end, and one that never ends needs *End kernel*
(`host.md` "Completion").

**History** (spec §3.3; 2.1). `query_history(workspace?, directory?, text?, after, limit)`
answers `history`: pages of entries, one per command submitted to a surface that exists and is
not ephemeral (run ID, exact text, surface, workspace it was shown in, working directory, start
time, status with exit code). Deleting a surface deletes its entries (spec §3.10); an ephemeral
surface records none, and a memory-only workspace's entries live in the daemon's memory only
(spec §10.5). Entries come **newest first** (descending run ID: the order of submission). With
`after`, the run ID of the last entry received, a page holds only entries whose run ID is lower
in that order, whether or not the entry it names still exists
(`console_domain::history::comes_after`). Every filter given must match: the workspace; the
directory, equal as an environment path; the text as a prefix or a substring, optionally
ignoring the case of ASCII letters (`console_domain::history::HistoryQuery::matches`). Not
mutating. The kernel adds each run's text to the shell's own history itself; the host protocol
has no `add_history`.

**Search** (spec §3.4 "search within output", §3.8, §10.5, F-019; 2.2).
`search(scope, text, ignore_case, after, limit)` answers `search_results`: a page of matches
in output, including output no client has loaded (`console_domain::search`). Not mutating.

- *Scope:* one cell (the output of each of its runs, its run history included, or the output an
  `Output` or startup-output `System` cell holds) or one surface (every cell of its document).
  `NOT_FOUND` for an unknown cell or surface; a scope of a later minor reads as none
  (`UNSUPPORTED`). Cross-surface search is P1.
- *What matches:* a literal text of 1 to 4,096 bytes without control characters (`UNSUPPORTED`
  otherwise; regular expressions may come in a later minor). With `ignore_case`, two characters
  match when their folded forms are equal: the lowercase mapping of each character as Rust's
  `char::to_lowercase` gives it at the daemon's `char::UNICODE_VERSION`, where that mapping is
  one character; a character whose lowercase form is several characters stands for itself
  (`search::fold_case`). Every searcher folds with that function; an index built at another
  Unicode version is rebuilt. Matches are leftmost first and do not overlap
  (`SearchQuery::find`). A logical line is searched whole: its segments are joined, so a match
  can start in one segment and run on into the next; a marker line ("cleared here") is no text
  and ends a logical line. A line of any length is searched in bounded memory
  (`search::OutputSearch` holds at most the query's longest match behind the newest segment and
  finds exactly what a whole-line search finds).
- *What is never searched:* lines removed by retention or a clear, and deleted cells and
  surfaces (spec §10.5: "Search never returns deleted or ephemeral content"). An ephemeral
  surface, or a cell of one, is not searched at all, and the reply says so: `unsearchable`, with
  no match and no `next`, apart from a search that found nothing. The text of cells (commands,
  drafts, Markdown) is document metadata that every subscribed client holds and searches itself
  with the same rule; the rows of a live screen become output lines when they scroll off or the
  run finishes, and a client searches the screen it shows itself. A run still running may gain
  lines after the search has passed it; a new search finds them.
- *A match* is `(cell, at, len)`: the run's cell or the cell holding the output; the position
  `at` = (output source, line, byte offset in that line segment) where it starts; and its length
  in bytes of the logical line's text, which runs on into the following segments when it is
  longer than the rest of its segment (at most 16 KiB: four bytes per character of the text).
- *Order and pages.* Matches come in the order of `SearchPosition`: output sources by ID
  (UUIDv7, the order they were created, so a cell's runs come in the order they ran), then line,
  then offset. It does not depend on where cells are in the document, so a search continues
  correctly while the document changes; a client that shows matches in document order sorts
  them itself. With `after` a page holds only matches after it, by comparison
  (`search::comes_after`), whether or not the source it names still exists. `limit` caps the
  count (0: the daemon's choice; at most 4,096, a larger limit is taken as 4,096). The daemon
  may end a page early, also with no match, to bound the work of one request; `next` is then
  present: every match up to and including `next` has been answered, `next` is after the
  request's `after`, and it is the position of the page's last match or a position after the
  end of every match answered. The client continues with `after = next` until a page comes
  without `next`. Pages, not a stream: every page fits a frame (4,096 matches are under
  400 KiB), and the daemon keeps no search state between requests, apart from which search of
  a scope is the newest on a connection: a page still waiting when the same connection sends a
  newer search of the same scope is answered `BUSY` (it was replaced, not failed). A client
  that still wants that page asks for it again; one that moved on ignores the answer.
- *Where a search resumes.* `after` is any position: usually a match received or a `next`, but
  a client may also start a search at a line of its own choosing (a find that begins where the
  user is, or searches backward in windows before the end of an output), and the daemon treats
  every position alike. The search
  resumes there as a search of the whole line would (`SearchQuery::resume_after`): when the
  text matches at `after`, at `after` plus the length of that match; otherwise at the character
  after `after`. From a match or a `next` it so finds exactly the whole line's matches that
  start after `after`. From any other position it searches the rest of the logical line as if
  the line began at `after` (`OutputSearch::resume`): for a text whose matches can overlap
  (`aa`, `aba`), the matches it finds in that line may then differ from the whole line's and
  overlap them.

**Clipboard** (spec §5.6, §12.2; 2.2; `console_domain::clipboard`). A program may ask to write
the clipboard (OSC 52 with data); a read is denied in the session host and never reaches the
daemon. The daemon is the one authority: it keeps, per kernel session and in its memory only,
a `ClipboardSession` (the verdict Allow, Deny, or Undecided; at most one open question; at most
one write held behind it) and the one client that writes. It decides from its own clipboard
setting for the workspaces that show the kernel session's surface (the strictest of Deny, Ask,
Allow; default Ask: "ask once per kernel session") and from the user's answer, never from
anything the session host says. The setting is kept by the daemon per workspace; 2.2 has no
request to change it: every workspace has Ask until a later minor adds workspace settings, or
Deny when the daemon was started with `--clipboard deny` (a daemon a client starts on demand
has Ask). Under Deny the setting decides at once; under Ask:

- *One question.* The first write asks: it goes as `clipboard_request` with `ask` to every
  client of 2.2 subscribed to the surface's document. Writes that arrive while the question is
  open replace one held write and are never asked about. With no such client subscribed (a 2.0
  or 2.1 client never sees a write) the write is dropped and the session stays undecided: no
  session-long deny, and the next write, once a client is attached, asks. When every asked
  client is gone without answering, the question closes the same way.
- *The answer.* `decide_clipboard(kernel_session, allow)` answers `clipboard_decided`: the
  kernel session and the verdict in effect. Only an answer to the open question counts: the
  first one decides; a repeat, and an answer while no question is open (a stale prompt
  answered after a reconnect, or after its question closed), change nothing and are answered
  with the verdict in effect, so the request is not mutating and carries no operation ID, and a
  stale prompt never makes a write happen. Every asked client gets `clipboard_settled` (the
  same message, as a stream message) and closes its prompt; then the session host is told.
  `NOT_FOUND` for a kernel session the daemon does not hold or that has ended. A verdict lasts
  for the kernel session (a restarted kernel is a new one) and lives in the daemon's memory
  only: a daemon that restarts asks again, as intended.
- *One writer per machine.* An allow makes the client that answered the kernel session's
  writer, and only the writer ever gets a write of it: first, as an allowed request before the
  settlement, the newest of the question's write and the write held behind it; then every
  later write. A write the session host held while the question was open reaches the daemon,
  and so the writer, only after the settlement. The other asked clients only close their
  prompts. When the writer's connection ends, the kernel session is undecided again: the
  session host is told, and its next write asks again. A deny stays when the client that
  answered leaves.
- *`clipboard_request`* (stream message): the kernel session, its surface, the write (the run in
  progress or none, the clipboard and/or primary selection, the text: at most 768 KiB, without
  NUL, empty clears), and `ask`. With `ask` the client asks the user and answers; a later
  request with `ask` for the same kernel session replaces the earlier one. Without `ask` the
  client is the writer: it writes the text to the named selections. A client writes the
  clipboard only for a request without `ask`: never on `clipboard_settled`, never on the reply to
  its own `decide_clipboard`. When its connection ends it drops the requests it holds and closes
  its prompts (a later write asks again). Of a kernel session at most two writes are on their
  way to the writer: one in its queue, and one waiting in the daemon behind it, a newer one
  replacing that one; so a program that writes in a loop never floods a client. The text passes
  through and is never stored. These are events, not one of the three kinds of synchronized
  data (spec §7.4): they go to the clients subscribed when they happen and are never replayed.
- *Verdicts on the wire* (`ClipboardVerdict`): `UNSPECIFIED` and a value the receiver does not
  know read as Undecided, never as an allow.

**Keys** (spec §5.5; 2.2). A key event may carry the character the key produces with Shift on
the current layout (`shifted`, character keys only) and its Windows virtual-key code
(`windows_vk`, 1 to 254), where the platform provides them. The modifier keys (left and right
Shift, Control, Alt, Super) are keys of their own, and so are the media keys (`NamedKey` 50 to
70); a modifier key's event holds the other modifiers held and may hold its own, which the
session host's encoder applies itself. A named key the receiver does not know is a key of a
later minor: it reads as `NamedKey::Other`, a key that produces nothing, and is passed on with
its value; it never makes an `input` invalid (common.proto, evolution rules). Even on a 2.2
connection an `input` of a key of 2.2 can be answered `UNSUPPORTED`: when the kernel's session
host speaks a host protocol below 1.2 (host.md "Keys (1.2)"), the daemon sends it nothing. A
client treats that answer as "key not delivered": it shows no error and does not repeat it.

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
listed in `end_kernels`, and only those of surfaces shown in no open view the action leaves
(`PERMISSION_DENIED` otherwise, and nothing changes). A client lists them for its dialog with
`console_domain::workspace::lifecycle::close_impact` over the views of `list_views`, the
surfaces of `list_surfaces`, and `list_kernel_sessions`, as the daemon does. The kernels' ends
and the action's own change are one transaction; the kernels are told to end after it.
`delete_surface` needs its kernel ended or named in `end_kernel`; it is answered `done` once the
deletion is durable: the named kernel is ending, every pane that showed the surface has left its
view (open or closed, each at a new revision), and the surface takes no new kernel, pane, or
title (`BUSY`). The surface is still listed until its kernel has ended; then it goes with its
document, runs, output, kernel session records, and history, also after a daemon restart.
Nothing ends a kernel because a connection closed.

**Restart** (spec §3.10, §6.6): `restart_kernel` answers the new kernel session at once; it is
stored and started once the old one has ended. Meanwhile a second `restart_kernel` of the
surface is `BUSY`; the new session may be resized (the size applies when it starts) and named in
`end_kernel`, `end_kernels`, and `delete_surface`'s `end_kernel`, where it stands for the
surface's kernel: the old kernel ends and the restart is called off. An `end_kernel` of the old
kernel calls the restart off too.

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

**Versions.** The negotiated version applies to the whole connection. On a 2.0 connection
`complete`, `query_history`, and sequenced IDs are answered `UNSUPPORTED`, and a 2.1 client does
not send them there (a 2.0 daemon would close the connection for an unknown request). Fields
added in 2.1 (`Line.kind`, `Run.type_ahead_discarded`) are ignored by a 2.0 receiver: a marker
line reads as an empty line. On a 2.0 or 2.1 connection `search`, `decide_clipboard`, and an
`input` whose key is a named key of 2.2 or later (`client::introduced_in`) are answered
`UNSUPPORTED`, and a 2.2 client does not send them there (`console-client` refuses them
without sending); the daemon sends no `clipboard_request` or `clipboard_settled` there. The fields added to a key
event in 2.2 (`shifted`, `windows_vk`) are ignored by an earlier receiver.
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
   in cells, and the first line still kept; and (2.1) the bytes of type-ahead the kernel
   discarded right before the run (spec §4.4 item 4), set when it starts, for the client to
   report with that run.
2. **Output lines.** `fetch_output` by `(source, first_line, max_lines)`, where the source is a
   run, or the cell holding background or startup output. Lines are immutable (text, style
   runs by byte length, OSC 8 link annotations, width in cells) and may be cached forever by
   `(source, index)`. Lines are never pushed. **Line indexes count segments:** a logical line
   longer than 16 KiB is carried as several lines, each but the last with `continues`; a
   client joins them for wrapping, copy, and search. **"Cleared here"** (spec §5.3; 2.1): where
   the program erased the display or the scrollback during the run, the output has a marker
   line of its own (`kind` `CLEARED`: no text, 0 cells, no `continues`), so indexes stay
   stable and append-only. It ends a logical line in progress even after a segment with
   `continues`; clients show it as a separator, and copy and search skip it.
3. **Live screens.** `subscribe_screen(run)`; the daemon sends a `screen` update with `reset`
   (blank screen of the terminal size, then rows), then updates with changed rows, cursor,
   modes (reverse video, mouse tracking, bracketed paste), alternate-screen flag, and title
   and working directory when they change. Slow clients get coalesced updates. Updates are
   validated on receipt: rows and cursor within the screen, title at most 1,024 characters
   without control characters (spec §12.2), valid paths.

After `subscribe_kernel_sessions` the daemon sends `kernel_session_changed` for every kernel
session it holds, one per frame, then one for each change, in the order the changes happened;
a client that falls behind may get only the latest state of a session (never one session's
change before another session's earlier one: a restarted kernel's end comes before its
successor's start). `unsubscribed` tells a client that
the daemon ended a subscription (deleted, run finished, or the client fell behind its bounded
queue: subscribe again).

## Not in this version

Additive later (new minor): search across surfaces (§3.8, P1) and by regular expression,
activity and notifications (§3.11), rich output and assets (§9), agents (§11), `is_complete`
and the user's own prompt (§3.3, P1).
