# Client protocol (client ↔ daemon)

Spec §7. Authoritative schema: `crates/console-protocol/proto/console/client/v1/client.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::client` and `console_protocol::common`. Contract version C-2.3, protocol
version **2.3** (a daemon of this build also serves 2.0, 2.1, and 2.2 clients; see "Versions").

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
  search pages 4,096 matches of under 100 bytes each, OSC 52 clipboard texts 768 KiB; (2.3) run
  batches 1,024 cells, runbook imports 4,096 cells and one frame together, item descriptors 1 KiB
  of fallback preview and 16 assets, 256 items per run or `Output` cell and 1,024 items and
  1 MiB of descriptors per document (a newer item removes the oldest, see "Typed output items and
  assets"), item contents 1 MB (the CROP message limit, spec §9.1), asset parts 768 KiB of assets
  of at most 100 MB, detected profiles 1,024 added and 1,024 changed, link URIs 8 KiB.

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
| Queries | `list_workspaces`, `list_views`, `list_surfaces`, `list_kernel_sessions`, `list_profiles` (paged; 2.3: with the default profile), `get_pane_draft`, `search` (paged; 2.2; 2.3: an item's fallback text), `get_workspace_settings` (2.3) |
| Workspace and layout | `create/rename/delete_workspace`, `create/rename/close/reopen_view`, `apply_layout`, `set_pane_state`, `create/rename/delete_surface`; (2.3) `set_workspace_settings`, `import_runbook`, `detect_profiles`, `set_default_profile` |
| Document | `insert_cell`, `edit_cell`, `move_cell`, `delete_cell`, `submit_command`, `run_cell`, `interrupt_run`, `cancel_run`, `clear_output`; (2.3) `set_run_marks`, `run_cells` |
| Kernel | `start_kernel`, `restart_kernel`, `end_kernel`, `resize` (with `claim_authority`) |
| Input | `input`: key, text, paste part, mouse, focus events for one running run (2.2: modifier and media keys) |
| Input editor (spec §3.3, §4.8; 2.1) | `complete`, `query_history` (paged) |
| Clipboard (spec §12.2; 2.2) | `decide_clipboard`; the stream messages `clipboard_request`, `clipboard_settled` |
| Subscriptions | `subscribe/unsubscribe_document`, `_screen`, `_kernel_sessions` (2.3: and `kernel_session_removed`), `_workbench` (2.3) |
| Fetches | `fetch_output`; (2.3) `fetch_item`, `fetch_asset` |
| Paths and links (spec §13.4; 2.3) | `translate_path`, `resolve_link` |
| Daemon control (spec §6.1, F-044) | `daemon_status`, `stop_daemon` (2.3: `hand_over`) |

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
- *An item's fallback text* (2.3; spec §9.1 "used for search"). With scope `item` a search
  covers the whole fallback text of one typed output item, cut into lines at each line feed and
  into segments of at most 16 KiB like output (`console_domain::item::fallback_lines`; a tab
  reads as a space), read one line at a time until the page is full
  (`console_domain::search::SearchQuery::item_page`). A match names the item (`item`, on every
  match of an item scope and on no other), the item's cell, and `at` the item's target (its run
  or its `Output` cell) with the line and offset in the fallback text: positions of an item
  scope are compared only with each other. The daemon sends a page with
  `console_protocol::client::search_results`, and a client checks it against the scope it asked
  with `search_page` (a match of the wrong scope makes the page malformed). `NOT_FOUND` for an
  unknown or removed item. The descriptors of a document's items are metadata every subscribed
  client holds, so a find over a surface asks the surface scope and each item scope, and keeps
  each match with its item: a match in an item's fallback text is never one in the output at the
  same position.

**Clipboard** (spec §5.6, §12.2; 2.2; `console_domain::clipboard`). A program may ask to write
the clipboard (OSC 52 with data); a read is denied in the session host and never reaches the
daemon. The daemon is the one authority: it keeps, per kernel session and in its memory only,
a `ClipboardSession` (the verdict Allow, Deny, or Undecided; at most one open question; at most
one write held behind it) and the one client that writes. It decides from its own clipboard
setting for the workspaces that show the kernel session's surface (the strictest of Deny, Ask,
Allow; default Ask: "ask once per kernel session") and from the user's answer, never from
anything the session host says. The setting is kept by the daemon per workspace and changed
with `set_workspace_settings` (2.3, "Workspace settings", which also settles an open question
the new setting decides); before 2.3 every workspace has Ask, or Deny when the daemon was
started with `--clipboard deny` (a daemon a client starts on demand has Ask). Under Deny the
setting decides at once; under Ask:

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
  answered leaves. Under the setting Allow (2.3, "Workspace settings") nobody answers: the
  writer is the longest-connected client of 2.2 or later subscribed to the surface's document
  when a write is delivered; it stays the writer until its connection ends, and the next write
  delivered then picks again.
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

**WSL2 kernels** (spec §6.10, §6.8; host 1.3). A profile of a WSL2 distribution (`ExecEnv::Wsl`,
"Ubuntu (WSL)") names no program: its kernel is the distribution user's default shell, found
inside the distribution, at Full level. Once such a kernel is ready, `KernelSessionInfo.wsl` says
how it runs, and stays with the session's record:

- through its agent: `user` and `shell` as the agent found them in `/etc/passwd` (untrusted text
  from the distribution, at most 256 bytes and an absolute path; both empty when it was out of
  bounds), and no `fallback`;
- in fallback mode (`wsl.exe` under ConPTY, at Raw level): `fallback` with its mode
  (`WSL_FALLBACK_MODE_WSL_EXE`) and its reason (`WslFallbackReason`), which the surface shows
  (spec §6.10 "the surface shows that it is in fallback mode"), and no user or shell.

A message with a fallback that also names a user or shell is malformed. A fallback mode or
reason the client does not know (a later daemon's), or `UNSPECIFIED`, reads as a fallback for an
unknown reason; the rest of the message is read as usual. When the WSL VM stops (`wsl
--shutdown`, a crash, an update) a WSL2 kernel session becomes `Lost(WSL_STOPPED)`: its run in
progress ends `INTERRUPTED`, and the document gets a `System` cell `session_ended` with that
reason ("Session ended — WSL stopped"); `restart_kernel` starts a new one. Kernels on the host
and the daemon are unaffected. Every kernel's environment names its daemon's release channel in
`CONSOLE_CHANNEL`, which `console` inside the kernel uses when it is given no `--channel`.

**Run marks** (spec §3.4 "pin run, bookmark", §10.3; 2.3). `set_run_marks(document, run,
pinned, bookmarked)` replaces a run's marks and answers the run; it works on a run of any status
and is the one change a finished run allows besides losing output (`Run.pinned`,
`Run.bookmarked`; `console_domain::run::RunMarks`). Last writer wins; a repeat of the marks a run
has changes nothing and sends no delta. The retention budgets prune marked runs last.

**Run batches** (spec §3.6 run all / run from here / run selection, F-026; 2.3;
`console_domain::batch`). `run_cells(document, cells, continue_on_failure)` queues one run of each
cell, in the order given, on the surface's live kernel, as `run_cell` queues one, and answers
`runs_queued`: the run IDs in the order of the cells.

- *Confirmed, always.* Before running more than one cell the client shows the commands and asks
  (spec §3.6; §21 decision 6: also for the user's own notebooks); each cell carries the revision
  the user confirmed, and any other revision is `STALE_REVISION`. So exactly what the dialog
  showed runs, whatever another client did meanwhile.
- *All or nothing.* One transaction queues every run, also across a crash, or nothing changes:
  `STALE_REVISION`, `NOT_FOUND`, `UNSUPPORTED` (a cell that is not a command cell, a cell listed
  twice, no cell or more than 1,024), `QUOTA_EXCEEDED` (a full cell), `BUSY` (no live kernel, or
  a Raw-level one). The transaction is published as consecutive deltas, one per cell (each fits a
  frame; together they might not), with nothing between them.
- *Stop at the first failure or interrupt.* When a run of the batch ends `INTERRUPTED`, or
  `FAILED` unless `continue_on_failure`, the daemon withdraws every later run of the batch that
  has not started, in the same transaction as that end: each is removed (`run_removed`, its cell
  loses it) and is never handed to the kernel, so a client never races the queue to stop it.
  `INTERRUPTED` stops the batch even with `continue_on_failure` (`batch::stops_batch`): it is
  the user's interrupt (`interrupt_run`, or a Ctrl-C key that ended the run, host.md "Interrupt
  and input"), and spec §3.6's option is about failures; so Ctrl-C ends a "run all" without a
  `cancel_run` per queued run. `SUCCEEDED` and `UNKNOWN` (cmd, Raw level) go on; a run cancelled
  with `cancel_run` does not stop the batch. Commands submitted after the batch queue behind it,
  as always.
- *Cells while a batch runs.* Deleting a cell whose run is queued or running is `BUSY`, as for
  any run. Editing a cell whose run is queued makes a draft and leaves the run's text as it was
  queued (a run keeps the exact text it runs, spec §3.6). The confirmation dialog shows each
  cell's draft when it has one, otherwise its text: what `run_cell` runs. A kernel's end or
  restart withdraws every queued run of its session, the rest of a batch with them ("No hidden
  replay").
- *Durable.* The daemon stores the batch with its runs, so the rule survives a daemon restart.
  Its origin is the user's (`RunOrigin::User`), except the first run of an imported cell.

**Imported cells and runbook import** (spec §3.7, §12.2 "Runbooks"; 2.3).
`import_runbook(title, profile, cells)` opens a runbook the client parsed
(`console_client::runbook`: export is client-side only): it creates a notebook surface from the
profile and its document with the cells in order, in one transaction, and answers the surface.
The request fits one frame and holds at most 4,096 cells, each a command (a fenced block for the
profile's kernel) or Markdown (notes, and blocks for other kernels with the client's notice).
`NOT_FOUND` for an unknown profile. Nothing runs and no kernel starts on open (spec §3.6 "No
hidden replay"); the surface is placed nowhere, and the client shows it with a layout
transaction. Its command cells are **imported** (`CommandCell.imported`): never with runs or a
draft, set only by an import (no update makes a cell imported), and cleared by the cell's first
run or an edit. That first run has origin `RUNBOOK`, which the cell header shows as the runbook
marker (spec §3.4); later runs are the user's.

**Typed output items and assets** (spec §2.3, §9.1, §9.5; 2.3; `console_domain::item`). A
program attaches typed results to its run through CROP (ADR-115; host.md "Rich output (1.3)").
Each item's *descriptor* (`OutputItem`) is document metadata (spec §7.4 kind 1): `item_added` and
`item_removed` changes, each in a delta with its target's record (see "Versions"), and the
snapshot's `items` after its cells and runs. It holds the ID, the
target (the run in progress when it was produced, or an `Output` cell), the kind (`console.table`,
`console.image`, `console.markdown`, `console.text`, or one of a later version: lowercase ASCII,
at most 64 bytes) and schema version, the start of the fallback text (at most 1 KiB) and its
whole length, the state (OK, or ERROR with a reason: an invalid or oversized payload, an asset
that is missing or over its quota), the payload's length, up to 16 asset references (ID, media
type, size up to 100 MB), the provenance (kernel session, run, producer PID when known), and when
it was taken. A run's items come before its end (the session host orders them with the run
events). Deleting a cell removes its items; a clear removes the output's items with its lines.

- *Where an item goes.* To the run in progress when its producer submitted it, a run of the
  kernel session whose endpoint took it (the daemon attaches nothing to another session's run).
  Outside a run, to the document's last cell when that is an `Output` cell of the same kernel
  session (its latest burst of background output, or a cell made for items before); otherwise
  the daemon appends a new `Output` cell of that kernel session, sealed and without lines, and
  attaches the item there (`Document::output_cell_for_item`, `Document::append_item_cell`).
- *Bounded metadata* (spec §7.4, §10.3; `console_domain::limits`, all *tunable*). At most 256
  items per run or `Output` cell, and per document at most 1,024 items and 1 MiB of descriptors
  (each counted as `OutputItem::budget_bytes`, at least its encoded size). An item is never
  refused for room: a new item for a full target removes that target's oldest item first, and
  one that would overfill the document removes the document's oldest items first, those of runs
  neither pinned nor bookmarked (and of `Output` cells) before those of marked runs, as retention
  prunes output. Each removal is a delta of its own (`item_removed` with its target's record)
  before the delta that adds the item (`Document::add_item`); `fetch_item` of a removed item is
  `NOT_FOUND`.
- *Asset quotas* (spec §9.5, §10.1 "Quota + LRU"; *tunable*). The daemon keeps at most 256 MB
  of assets per kernel session (spec §9.5's per-session number), 512 MB per document, and 1 GB in
  all. An upload reserves its whole declared size from its first part on (it evicts nothing then:
  the least recently used assets make room for it once it is complete, so an upload that never
  finishes costs no other asset), and unfinished uploads hold at most half of a session's quota
  and half of the total, so a producer that trickles an upload cannot pin more. Each item's content
  (its payload and its whole fallback text) counts against its document's quota and the total.
  Assets and item contents are not output and do not count against the output budgets of spec
  §10.3. When a quota is full the least recently used assets go first, those of pinned or
  bookmarked runs' items last; their descriptors stay. An asset that would exceed a quota even
  then is not stored, and its item becomes an ERROR item ("over its quota"); an item whose
  content would exceed one keeps only the start of its fallback text, as an ERROR item. A kernel
  session has at most 16 uploads unfinished at a time, and an upload that receives nothing for
  60 s is given up; an item naming such an asset becomes an ERROR item too. An asset the
  daemon's store fails to keep (a failed write or flush) ends the same way: an item that names it
  is an ERROR item, also one already added (replaced in place by a delta). An upload goes on
  across a daemon restart from the parts the daemon had acknowledged; its 60 s count from its
  host's reconnection.
- `fetch_item(item)` answers `item_content`: the payload (for a kind the daemon knows, the
  canonical JSON it validated for that kind; empty for an error item) and the whole fallback
  text, together at most 1 MB, so one frame. Immutable: cache it by item ID. `NOT_FOUND` once
  removed.
- `fetch_asset(asset, offset, len)` answers `asset_part`: bytes from `offset`, at most `len` (0:
  the daemon's choice) and 768 KiB, at least one while any remain, with the asset's size.
  Immutable. `NOT_FOUND` for an evicted asset, and for one that never arrived whole (the daemon
  serves only complete assets of the session that sent them): the client shows the fallback
  text.
- Everything an item carries is untrusted (spec §12.1): a client renders a kind it knows with its
  own trusted renderer, decodes images off the UI thread under the quotas of spec §9.5 (50
  megapixels and 100 MB decoded per image, 256 MB per kernel session), and shows the fallback
  text for an unknown kind or version, an error item, or a missing asset. No producer supplies UI
  code.
- *Search* covers the whole fallback text through an item scope (`Search.scope.item`, see
  "Search"); export uses `fetch_item`.

**Workspace settings** (spec §10.6, §12.2; 2.3). `get_workspace_settings(workspace)` answers the
workspace's settings: its clipboard setting (Ask, Allow, Deny) with a revision of their own (0
while they are the defaults, then +1 per change; renaming the workspace does not change it).
`set_workspace_settings(workspace, expected_revision, clipboard)` replaces them
(`STALE_REVISION` for another revision; `UNSUPPORTED` for an unspecified or unknown policy, never
read as a weaker one) and answers the new settings; the workbench stream carries them. A daemon
started with `--clipboard deny` drops every write whatever the settings say (a floor).
*Settle on a setting change:* the daemon applies the new setting to every kernel session of a
surface the workspace shows, as the strictest of the workspaces that show it
(`ClipboardSession::policy_changed`). Allow or Deny decides an open question as an answer would:
the asked clients get `clipboard_settled` and close their prompts (after Allow the newest of the
question's write and the write held behind it is delivered first, to the writer of "Clipboard":
under the setting, the longest-connected client of 2.2 or later that shows the surface), and the
session host is told. A verdict that came from a setting goes back to undecided when the setting
returns to Ask (the next write asks); one the user gave stays. A layout transaction, a view's
close or reopen, or a workspace's deletion that changes which workspaces show a surface changes
its strictest setting too: the daemon applies it the same way, in that change's transaction and
before any later answer, so an answer that arrives under a setting now Deny finds the question
settled and delivers nothing.

**The workbench stream** (spec §7.3 "Subscriptions"; 2.3). The workspaces, views, surfaces, and
profiles, the default profile, and workspace settings are synchronized like document metadata
(spec §7.4 kind 1: small, ordered, replayable): the paged lists are the snapshot, and
`workbench_event` stream messages the ordered deltas. `subscribe_workbench(resume_after?)`
answers `workbench_subscribed { resumed, seq }`.

- Events carry sequence numbers of their own, +1 per event, per daemon instance (another
  `daemon_instance_id` voids them). With `resume_after` the daemon sends the later events if it
  still keeps them (at least the last 4,096 events, `client::WORKBENCH_EVENTS_KEPT`, or the last
  16 MiB of them, whichever is less *(tunable)*): `resumed`, and `seq` is `resume_after`.
  Otherwise `seq` is the last event so far, events from `seq + 1` follow,
  and the client lists everything again after the reply. A client sends `resume_after` only to
  the daemon instance its events came from: after a reconnect to another `daemon_instance_id` it
  drops it and subscribes afresh (the daemon cannot tell a number of another instance that
  happens to be within its own range).
- An event is one record created or changed, sent whole (workspace, view, surface, profile,
  settings), one deleted (by ID; IDs are never reused), or the new default profile. Events come in
  the order of the changes, each after its change is committed. The reply to the request that
  made a change usually follows the change's event, but can come before it while the client's
  stream is held back (the daemon never holds a reply for an event); so a client applies list
  pages, replies, and events in arrival order by revision: a record of a lower revision than the
  one held is ignored. Every event fits a frame.
- A client that falls behind gets `unsubscribed` (`workbench`, `OVERRUN`) and subscribes again
  with `resume_after`. Two windows and `console ls` rely on it instead of listing after each
  change.
- A deleted surface's kernel sessions leave the kernel session subscription:
  `kernel_session_removed` once the daemon no longer holds their records (after the kernel has
  ended), to subscribers of 2.3; a subscriber forgets the session.

**Profiles** (spec §6.10, §10.6, F-040; 2.3). `list_profiles` pages carry the default profile
(`default_profile`, empty: none). `detect_profiles` detects the machine's profiles again
(the shells of spec §10.6 and each WSL2 distribution, `wsl.exe --list --verbose` with the Lxss
registry key as fallback) and answers `profiles_detected`: the IDs added and those whose launch
changed. Nothing is deleted: a profile no longer found stays, because surfaces refer to it. It
answers once detection has ended (about 10 s at most); `BUSY` while another runs.
`set_default_profile(profile)` makes any profile the default (`NOT_FOUND` for an unknown one).
Profiles of a WSL2 distribution (`ExecEnv::Wsl`) are stored and served like any other. Both
changes reach the workbench stream.

**Paths and links** (spec §13.4, F-039; 2.3). Translation happens only at user-visible
boundaries, inside the distribution, never by rewriting strings in a client.

- `translate_path(path, to)` answers `translated_path`: the same file in environment `to`. Host
  to host is the path itself; to or from a WSL2 distribution the daemon asks a live kernel
  session of that distribution, whose session host asks its agent (`wslpath` rules, host.md
  "Paths and links (1.3)"): Windows → WSL2 gives `/mnt/<drive>/…` (or the distribution's
  automount root), WSL2 → Windows `\\wsl.localhost\<distro>\…`; between two distributions through
  the Windows form. The path is absolute (`EnvPath::check_absolute`: drive-absolute, UNC, or
  `/…` on the host; `/…` in a distribution), checked by the client before it sends and by the
  daemon and the session host again: a relative or option-like path (`-u`) is `UNSUPPORTED` and
  never reaches the agent, which passes the path to `wslpath` as data (no shell, after `--`).
  `NOT_FOUND` when no live kernel session of the distribution can translate, `UNSUPPORTED` for an
  invalid path or one without a form there, `BUSY` when the agent did not answer within 2 s
  *(tunable)*, or when 16 path and link questions are outstanding on that session host already
  (`host::MAX_PATH_QUESTIONS`). Quoting for the target shell is the client's.
- `resolve_link(kernel_session, uri)` answers `resolved_link`: the file a `file:` URI printed in
  that kernel session names (OSC 8 or a detected link), as its path in the kernel's environment
  and as `host_path`, where the host opens it (the same path for a host kernel,
  `\\wsl.localhost\<distro>\…` for WSL2). Only `file:` URIs of at most 8 KiB without control
  characters whose host is empty, `localhost`, or this machine (a remote host is `UNSUPPORTED`);
  a client opens `http`, `https`, and `mailto` itself. For a WSL2 kernel the agent resolves it
  inside the distribution (within 2 s, `BUSY` otherwise, or with 16 questions outstanding).
  Nothing is opened: the client opens `host_path` on the user's action only (spec §12.2 "Links").
- *`host_path` is always a file of this machine* (spec §12.2: `file` links of local kernels
  open without confirmation). After percent-decoding, it is drive-absolute (`C:\…`, `C:/…`) or
  `/…`, never a network or device path: nothing that starts with two separators of either kind or
  mixed (`\\server\…`, `//server/…`, `\/server`, `/\server`, `\\?\UNC\…`, `\\.\…`, `\\?\…`),
  which a click would open over the network (an SMB connection that leaks NTLM credentials) or as
  a device, so `file:////server/share` and `file:///%5C%5Cserver%5Cshare` are `UNSUPPORTED`. The
  one exception is `\\wsl.localhost\<distro>\…` and `\\wsl$\<distro>\…` for the kernel's own
  WSL2 distribution, without a `..` component. For a host kernel `path` is `host_path`; for a WSL2
  kernel `path` is in the kernel's own distribution (`ResolvedLink::check_for`). The daemon
  checks this before it answers (`console_domain::env::EnvPath::check_local_file`), the session
  host answers NONE rather than send another, and the client checks again on receipt
  (`ResolvedLink::try_from`): a daemon or host of another build cannot make a client open one.

**Typing indicator** (spec §4.6, §7.6, Scenario K; 2.3). `kernel_session_changed` also carries
the time of the last typing the daemon accepted for the session (`last_input_at_ms`, absent:
none since the daemon started) and whether it came on this connection (`last_input_here`).
Typing is what makes a client the size authority (spec §7.6): a key press or repeat, text, a
paste; not a key release (a window that loses the focus releases the keys still held), a focus
report, or a mouse event. The daemon reports typing only when the typing connection changed or
its last report is older than 2 s *(tunable)*, so typing never floods the subscribers; such a
report is the session's status unchanged, and goes to connections of 2.3 only. A pane shows
"another client typed here" while the last typing is another connection's and less than 10 s
*(tunable)* plus those 2 s old, so at least 10 s after the last key
(`client::LastInput::another_client_typed`; one machine, one clock). A client that reconnected
sees its own earlier typing as another's until it types again.

**Daemon control.** `daemon_status` answers the daemon version, channel, instance ID, uptime,
connected clients, and live kernel sessions, and (2.3) its build. `stop_daemon` is refused with
`BUSY` while kernel sessions are live unless `force` is set; with `force` the reply lists the
kernel sessions that end, and the daemon then ends them and exits. The daemon never ends a kernel
without that explicit choice.

- *Build* (spec §6.8; 2.3). `HelloAck` and `daemon_status` name the build the daemon runs from
  (`build`: 1 to 64 ASCII letters, digits, `.`, `_`, `-`; `build_installed_ms`; empty and 0
  without a build directory). Builds of a channel are ordered by (installed, name), so a GUI of a
  newer build sees that the daemon it found is older and offers *Keep it running* or *Restart the
  engine* (spec §6.8).
- *Hand-over* (2.3; `stop_daemon` with `hand_over`, `UNSUPPORTED` with `force`). The daemon exits
  without ending any kernel session, never `BUSY`: it makes durable everything it acknowledged,
  answers with no `ending_kernels`, closes its connections, and exits. Its session hosts keep
  their kernels and wait for the next daemon, which reconnects to them (host.md "Connection"); the
  client starts that daemon (the newer build). An upgrade without a kill; a daemon of 2.2 would
  read the field as a plain stop, so a client never sends it there. *Who starts the next daemon:*
  session hosts never start a daemon; they wait for one to reconnect. A client that finds no
  daemon and starts one must start the newest daemon build installed for its channel (builds
  ordered by (installed, name)), never its own build's when a newer one is installed, so a client
  of the old build cannot bring the old daemon back during a hand-over: whoever starts first, the
  newer build runs, and the channel's lock keeps it to one (ADR-115 "Hand-over").
  `console-client` does so (`start::newest_daemon_program`): a client that runs from a build
  directory starts the daemon of the newest build of its channel in the same install root,
  provided the root is the user's own (`builds::is_trusted_root`: on Linux and macOS owned by
  the user and writable by no one else; on Windows the per-user root under `%LOCALAPPDATA%`,
  which only the user, SYSTEM, and the Administrators may write, each of whom could already
  replace the client's own build). A client outside a build directory (a cargo target
  directory) starts the daemon beside it.

**Paste.** A paste larger than one frame is sent as several `paste` parts in order, the first
with `first`, the last with `last` (a paste that fits is one part with both). The daemon keeps
one paste open per kernel session (`console_domain::input::PasteOrder`): while it is open,
other input to the session is answered `BUSY`, on a 2.3 connection with the reason
`PASTE_OPEN` ("Errors"): it got no number in the session's input order, and the client may
send it again once the paste ended (the GUI does, for a few seconds, so that a key typed in one
window while another pastes is not lost); a part that does not continue it (another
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

On a connection of 2.2 or earlier every request of 2.3 is answered `UNSUPPORTED`
(`client::introduced_in`): `set_run_marks`, `run_cells`, `import_runbook`, `fetch_item`,
`fetch_asset`, `get/set_workspace_settings`, `subscribe/unsubscribe_workbench`,
`detect_profiles`, `set_default_profile`, `translate_path`, `resolve_link`, a `search` of an item
scope, and a `stop_daemon` with `hand_over`; a 2.3 client does not send them there
(`console-client` refuses them without sending: a daemon of 2.2 would end the connection, or read
`hand_over` as a plain stop). The daemon sends no `workbench_event` or `kernel_session_removed`
there (`client::stream_introduced_in`). The fields added in 2.3 are ignored by an earlier
receiver and absent from an earlier sender: `OutputSize.removed` (absent: the reason was not
recorded), `CommandCell.imported` and `Run.pinned`/`bookmarked` (false), the snapshot pages'
`items`, `Profiles.default_profile`, `KernelSessionChanged.last_input_*`, the `build`
fields, and `SearchMatch.item`. The item changes of a delta (`item_added`, `item_removed`) are new
arms of a oneof, which an earlier reader cannot skip (an unknown change makes its delta invalid):
the daemon sends a subscriber of 2.2 or earlier each delta without them (`client::without_items`)
and each snapshot page without its `items` (a page that held only items reaches it empty). Every
item change comes with its target's record in the same delta (the run, or the `Output` cell at its
next revision; `Document::apply` refuses one without), so what remains is never empty and keeps
its sequence number. Such a client sees an `Output` cell the daemon made only for items as an
empty `Output` cell. One function applies all of this to every stream message on its way to a
connection (`client::stream_message_for`: nothing of a later minor, items stripped below 2.3),
and the daemon sends every stream message through it. A daemon of this build negotiates 2.3 and
serves its requests, typed output items included (`fetch_item`, `fetch_asset`, and a `search` of
an item scope), except those it does not serve yet: for a WSL2 distribution, `translate_path` is `NOT_FOUND` and `resolve_link` `UNSUPPORTED` (until
it asks the distribution's agent); and `detect_profiles` does not detect WSL2 distributions yet.
The stand-in daemon `console_client::fake::NotebookDaemon` serves all of them.
## Errors

Exactly the codes of spec §7.3: `STALE_REVISION`, `NOT_FOUND`, `PERMISSION_DENIED`,
`QUOTA_EXCEEDED` (a bound would be exceeded), `UNSUPPORTED` (also for a malformed request),
`INCOMPATIBLE_VERSION`, `BUSY` (the target's state does not allow it), `INTERNAL`. Messages
never contain terminal output, command text, or secrets.

Since 2.3 an error may carry a machine-readable `reason` (`ErrorReason`,
`console_protocol::common::ErrorReason`) where the code alone does not let a client act on it;
it is never sent on a connection of an earlier minor, and an unknown value reads as none. One
so far: `PASTE_OPEN`, with `BUSY` for an `input` while another client's paste is open on the
kernel session ("Paste"). A `BUSY` without a reason (the run is not running, the session's input
is backed up) says nothing about when trying again could succeed.

## Synchronization (spec §7.4)

Three kinds of data, one mechanism each. No message lays text out for a client's width.

1. **Document metadata.** `subscribe_document` (optionally `resume_after` a sequence number)
   answers `document_subscribed`. Then either `snapshot_page` frames (pages from 0, `more` on
   all but the last) followed by deltas, or just the deltas after `resume_after`. Each
   `delta` has the next per-document sequence number (+1, no gaps) and an ordered list of
   changes: cell inserted / updated / moved / deleted, run updated / removed. Applying them to
   a snapshot with `console_domain::document::Document::apply` reproduces the daemon's
   document. Run metadata carries the output size: line segments, bytes, longest logical line
   in cells, and the first line still kept (2.3: and why lines were removed); and (2.1) the
   bytes of type-ahead the kernel discarded right before the run (spec §4.4 item 4), set when it
   starts, for the client to report with that run. Since 2.3 the metadata also holds run marks,
   imported cells, and typed output item descriptors (item added / removed changes, snapshot
   `items`); item contents and assets are fetched (`fetch_item`, `fetch_asset`), never pushed.
   The workbench records (workspaces, views, surfaces, profiles, settings) are metadata of the
   same kind: the paged lists are their snapshot and the workbench stream their ordered deltas
   (see "The workbench stream"). No fourth kind of data exists.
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
session it holds, one per frame, then one for each change, in the order the changes happened
(on a 2.3 connection also a status unchanged but for its last typing: "Typing indicator");
a client that falls behind may get only the latest state of a session (never one session's
change before another session's earlier one: a restarted kernel's end comes before its
successor's start). Since 2.3 each carries the session's last input for the typing indicator
("Typing indicator"), and `kernel_session_removed` says that the daemon no longer holds a
session (a deleted surface's). `unsubscribed` tells a client that
the daemon ended a subscription (deleted, run finished, or the client fell behind its bounded
queue: subscribe again).

## Not in this version

Additive later (new minor): search across surfaces (§3.8, P1) and by regular expression,
activity and notifications (§3.11), kitty graphics (§9.4), agents (§11), `is_complete` and the
user's own prompt (§3.3, P1).
