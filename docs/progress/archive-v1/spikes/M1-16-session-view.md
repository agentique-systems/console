# M1-16 — the session view: design notes, measurements, requests

`console_ui::session::SessionView` (crate `console-ui`, `src/session/`). Everything here was
built and tested on GPUI's headless test platform; no window was opened.

## 1. How a frame is built

The view renders one container (`div`, a group named "Session blocks", key context
`SessionView`) with one custom element in it. That element builds the frame in **prepaint**,
when the pane's bounds are known (`SessionView::build_frame`, `src/session/frame.rs`):

1. Cell metrics and bounds give `cols × rows` (`grid_size_for`). The size rule is in §3.
2. `DocumentView::frame(now, overdraw)` is called once. Its requests go to the transport.
3. For each block of the plan, top to bottom: the chrome is laid out as a root element
   (`AnyElement::layout_as_root`), so its height is known before the rows are placed; the
   rows are a `terminal_grid` over a cached row snapshot, absolutely positioned.
4. Heights that differ from the plan's are reported with `set_measured` after the plan is
   dropped; a frame that reported a different height asks for one more frame.

The children are placed with `prepaint_at`, the way GPUI's `uniform_list` places items. Paint
order is also tab order: the terminal with the rows, the chrome of the blocks, the status
line, "jump to bottom".

Layout units are **device pixels** (`geometry::Units`): the row height of the terminal font is
a whole number of them at every scale factor, and a position becomes `f32` only relative to
the pane.

Why prepaint and not `render`: `render` runs before layout, so it only knows the size of the
previous frame. Built in prepaint, the size sent to the daemon, the plan, and the positions
all come from the same bounds, and a header's real height is used in the frame that first
shows it.

### Notifying during a draw

`cx.notify()` during a draw is dropped by GPUI (`window.rs`, `invalidate_view`). A frame that
wants another one sets `BuiltFrame::wants_frame`; the element asks through `Window::defer`.
There are two kinds of reason, and they are kept apart (`frame::Wants`):

- **progress**: a size to confirm, or blocks still waiting for a first height estimate. Finite
  by construction (a size needs exactly one confirming frame; the list gets shorter), and
  never capped. (Review round: the confirmation used to count against the cap, so after
  eight frames of a drag the last size was never confirmed.)
- **correction**: a height laid out differs from the plan's. At most 8 frames in a row may ask
  for this (`MAX_FRAME_STREAK`), so a disagreement between this code and the model cannot
  draw forever.

`SessionViewStats::self_requested_frames` counts both; every idle test asserts that it does
not move.

### Requests leave by a task

`Shared::send` queues a request and a task on the UI thread hands the queue to the transport
when the current update has returned. The view sends while it is being updated and while a
frame is drawn; a transport that answers at once (an in-process daemon, a test double) would
otherwise call `SessionView::receive` on a view in the middle of an update, which GPUI
answers with a panic. Queued, `receive` from inside `send` is simply allowed
(`rules::a_transport_may_answer_from_inside_send`). Order is kept: one queue, one loop, and
a request queued while the transport runs is handed over by the same loop. The alternative
(assert in debug, drop in release) would have kept a contract that the type system cannot
show; the cost of the queue is that input bytes leave when the event handler has returned,
not inside it.

## 2. Caches

Per block of the last plan (`cache::BlockCache`, dropped when the block leaves the plan):

| What | Key | Notes |
|---|---|---|
| row snapshot (`Arc<GridSnapshot>`) | block revision, layout epoch, row range, which rows are loaded, columns | a cursor change copies the rows and keeps the snapshot revision, so the accessibility text is not rebuilt |
| shaping cache (`GridCache`) | one per region | the painter's contract: sharing one cache between regions would discard every other region's rows each frame |
| header content (`Arc<HeaderContent>`) | **every input**: block id, command metadata, lifecycle, trust, execution environment, collapsed, row count, "command was cut", "collapsing does something" | **closed blocks only**; a running block's content is derived on every frame (STATUS F-43). The revision is not the key: trust changes without it (contract C-1.3, and a snapshot at the same revision). The kept `CommandHeaderModel` is taken apart without `..`, so a new field does not compile until it is compared (`cache::CommandChrome::derived_from`) |
| header height | block revision, layout epoch | measured by the layout |

Rows are clipped to the pane's columns **before** they are copied (`convert::grid_row`), so a
1,000-column row costs 80 cells in an 80-column pane.

## 3. Decisions the brief asked for

**Size.** A size is settled when two frames in a row compute it (`geometry::SizeSettle`). The
frame that sees a new size asks for one more frame; that frame applies the size: `set_layout`
on the model and one `Resize`. Nothing is sent before the first size has settled, not even
the subscription, so the first subscribe request carries the real width. A pane that is
hidden or smaller than one cell sends nothing.

**Key bindings** (`session::default_key_bindings`). GPUI dispatches bindings before the
terminal's key encoder, and `TerminalInput` encodes every key that no binding takes, so
"bubble after the terminal where the application has not claimed them" cannot be had: the
terminal never declines PageUp. The contract instead:

| Keys | Context | Action |
|---|---|---|
| Shift+PageUp/PageDown/Home/End | `SessionView && !alt_screen && !passthrough` | scroll |
| F6 | `SessionView && !alt_screen && !passthrough` | focus the first block header |
| PageUp/PageDown/Home/End, Tab, Shift+Tab, Escape | `SessionView && !TerminalInput` | scroll; next/previous stop; back to the terminal |

Plain paging keys, Tab and Escape in the terminal are the session's. **Plain End is the
shell's key** (end of line); Shift+End returns to the newest output. This differs from the
wording of spec §7.2 ("pressing End re-enables it"): in a terminal, End has to reach the
shell. Typing does what §7.2 wants: input that is sent while the pane is scrolled up returns
it to the bottom (so does End, as input).

**Passthrough** (spec §7.4 priority 2): `SessionView::set_passthrough(true)` puts `passthrough`
into the key context of the view and of the terminal; the first two rows then do not match
(GPUI evaluates `!` against the whole context stack) and the keys reach the encoder.

**Focus.** The block chrome is *not* inside `TerminalInput::element` (its child must not be
focusable): the chrome is painted after the terminal, as siblings. A header that had the
focus and leaves the screen gives the focus back to the terminal (`on_focus_lost`). A key
that types while a header, an action or a control has the focus moves the focus to the
terminal and is delivered there; Enter and Space activate the control instead.

**Mouse.** Mouse modes are passed to `TerminalInput` **only while the alt screen is shown**.
Its cells are relative to the pane, which is the program's screen there. In the block list
the screen starts under a header, down a scrolled list, above a remainder: a report would
name a cell the program did not draw. Until the input element can be given the screen's
origin (request 5), a mouse mode on the primary screen reports nothing: the wheel scrolls
the list and clicks are the view's. This is a known limitation for programs that use the
mouse without the alt screen (`fzf --height`, some prompts).

**Anchoring.** One rule beyond the model's: a block that was never laid out and whose rows
start above the pane is drawn as the model has it; then it is given an ordinary header's
height, and the scroll position moves by the same amount when the viewport is anchored in
that block. `flow::a_block_first_seen_at_the_top_edge_gets_its_header_above_the_pane` holds
the rows on screen to exactly the wheel's distance, for a long block and for a short one.

What remains (request 1 in §5 removes it): a header-bearing block that was never laid out and
comes into the pane **below** the top edge (a scroll of more than the overdraw, half a pane)
grows by its header when it is first shown, and pushes what is below it down by as much.
Blocks that pass through the overdraw first get their estimate there, unseen.

**Placeholders.** A row that is not in memory is a row with one dim `⋯`, so "not loaded" is
not mistaken for "blank".

**Bounds.** Accessible text of a block region: the rows on screen, at most 500 rows and
64 KiB (`region_text`). Status line and preedit text: one line of 240 columns. Chrome of one
block: never taller than the pane. Snapshot: at most 4,096 rows.

## 4. Measurements

Headless, debug build, machine in use: **indicative only**, no spec metric is claimed.
Pane 800 × 600 logical pixels, test text system. `tests/session/scale.rs`.

| Counter | 1,000 blocks | 100,000 blocks |
|---|---:|---:|
| rows painted, steady frame | 30 | 30 |
| blocks in the plan | 14 | 14 |
| chrome elements built | 2 | 2 |
| rows converted, steady frame | 0 | 0 |
| model block-table visits per frame | 28 | 28 |
| height-index node visits per frame | 52 | 63 |
| one page scroll: frames / requests / rows converted / block visits | 4 / 8 / 44 / 121 | 4 / 8 / 44 / 121 |
| view caches (row snapshots and content text) | 4,455 B | 4,553 B |
| time per steady frame (indicative) | 0.8 ms | 0.8 ms |

Idle (`tests/session/idle.rs`, simulated time): quiet session 0 frames in 10 minutes; running
header on screen 10 frames in 10 s; running header scrolled away 0; failed fetch 1 frame at
500 ms; focused blinking cursor 2 frames per second; reduced motion 0. No animation frame is
ever requested.

Allocation counts were not taken: the counting allocator of `console-render`'s cost test is
private to that crate's tests.

**Seeded defects.** Seven deliberate defects were put into the view one at a time (no scroll
compensation; a `Resize` on every frame; headers built in the overdraw; no first height
estimate; rows not clipped; a never-measured header built above the top edge; an extra
request per action). Five failed tests at once. Two (the first and the sixth) passed all
tests, so `a_block_first_seen_at_the_top_edge_gets_its_header_above_the_pane` and
`a_new_command_appears_with_its_header_in_one_frame` were added; all seven fail now.

## 5. Requests to other modules

1. **`console_render::document` (M1-10): chrome for blocks that were never laid out.**
   A block's estimate is its rows alone until its first measurement, so (a) a block with a
   header and **no rows** has no height, is never in a plan, and can never be measured; (b)
   every header appears one frame after its block. Requested:
   `DocumentView::set_default_chrome(&mut self, estimate: fn(&BlockView) -> u64)`, applied to
   every block whose chrome was never measured.
   *Workaround here:* `SessionView::premeasure` calls `set_measured` with an estimate for
   blocks named in deltas and for row-less blocks of a snapshot (at most 4,096 per frame).
   The list of waiting blocks holds at most `max_blocks` ids and loses none of a live block:
   when it is full, ids of blocks that are gone and repeated ids are taken out first.
2. **`console_render::document`: `AltScreenView::revision: u64`**, raised by every patch.
   *Workaround:* a counter raised on every delta and subscribe response.
3. **`console_render::document`: collapsing a block below the limit**, for example
   `set_collapsed(block, Option<bool>)`. Today `ToggleCollapse` changes nothing for a block
   that would not collapse by itself, so the view takes it out of the header's actions
   there (lead's decision).
3a. **Done, by the lead's grant: `console_ui::blocks` draws the collapse toggle only when
   `HeaderContent::actions` has it** (`blocks/header.rs`, `header_element`; the rule the
   other action buttons already followed). It was drawn unconditionally before. The one
   change in `blocks/**`, with one test in `tests/blocks.rs`
   (`a_header_without_the_collapse_action_has_no_toggle`); the chrome's existing tests pass
   untouched, and none of its docs promised a toggle on every header. At view level
   `rules::collapsing_is_offered_only_where_the_model_collapses` holds what is painted to
   what is offered and walks the focus order past the missing toggle.
4. **`console_ui::input` (M1-14): `TerminalInput::set_tab_stop(bool)`.** GPUI reads
   `tab_stop` from the tracked copy of the focus handle, which is private. Without it the
   terminal is not a tab stop: Shift+Tab from the first header wraps to the last control.
5. **`console_ui::input`: an origin for the cell grid**, for example
   `set_grid_offset(Point<Pixels>)`. Mouse cells are relative to the pane; in the block list
   the active block's screen does not start at the pane's top. Until then mouse modes are
   withheld outside the alt screen (§3 "Mouse").
6. **`console_ui::blocks` (M1-11): `CommandHeaderModel::command_truncated: bool`**, so the
   header does not offer Copy command and Rerun for a cut command. *Workaround:* the view
   removes the two actions from the built `HeaderContent` and drops the action if it arrives.
7. **Contract C-1.2: `BlockInfo.fallback_text`** (spec §8.2). Without it an error block shows
   the kind id only.
8. **`console_ui::input`: a kind on `InputRequest::Send`** (`Key`, `Text`, `Paste`, `Mouse`,
   `Focus`). The view must tell the user's input from the terminal's own reports (only the
   former returns a scrolled pane to the bottom). *Workaround:* a send that ends with the
   encoder's focus report, while focus reports are on, is taken for one (§10).

## 6. Open design points

- F6 as the default key that leaves the terminal for the block chrome (TUI programs use F6;
  passthrough gives it back to them).
- Plain End is the shell's; Shift+End jumps to the bottom (differs from §7.2's wording).
- No mouse reports outside the alt screen (§3 "Mouse").
- A block below the collapse limit cannot be collapsed at all until the model supports it
  (request 3); its header has no toggle.
- The status line covers the first row of the pane.
- `Text`, `Image`, `Table` and `Error` blocks are shown as error blocks until they have
  renderers.
- `Resize` is not sent again after `ConnectionReset`; `SessionView::grid_size` has the value.
- A header whose height differs from its estimate displaces the blocks below it for one
  frame.
- Polite announcements of the active region (spec §7.5) are not implemented.

## 7. Public API of `console_ui::session`

```rust
pub trait SessionTransport: 'static { fn send(&mut self, request: SessionRequest); }

pub enum SessionRequest {
    Document(console_render::document::Request),   // Subscribe | SetWindow | FetchRows
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },               // never zero; once per settled size
    Action { block: BlockId, action: BlockAction },// never ToggleCollapse
}

pub enum SessionMessage {
    Subscribed(pb::DocumentSubscribeResponse),
    Delta(pb::DocumentDelta),
    Rows { request: pb::BlockRowsRequest, response: pb::BlockRowsResponse },
    RowsFailed(pb::BlockRowsRequest),
    Modes(console_input::TerminalModes),
    ConnectionReset,
}

pub struct SessionViewOptions {                    // Default: 13 px, dark themes, host
    pub font: Option<Font>, pub font_size: Pixels,
    pub terminal_theme: Arc<TerminalTheme>, pub block_theme: BlockTheme,
    pub exec_env: ExecEnv, pub limits: ViewLimits,
    pub cursor_blink: bool, pub wall_clock: Option<Timestamp>,
}

pub struct SessionView;                            // Render + Focusable
impl SessionView {
    pub fn new(document: DocumentId, transport: Box<dyn SessionTransport>,
               options: SessionViewOptions, window: &mut Window, cx: &mut Context<Self>) -> Self;
    pub fn receive(&mut self, message: SessionMessage, cx: &mut Context<Self>);
    pub fn stats(&self) -> SessionViewStats;
    pub fn document(&self) -> &DocumentView;       // sync state, viewport, memory
    pub fn last_frame(&self) -> &FrameRecord;      // what the last frame showed
    pub fn grid_size(&self) -> Option<(u16, u16)>; // the size last sent
    pub fn is_following(&self) -> bool;
    pub fn pending_paste(&self) -> Option<PendingPaste>;
    pub fn confirm_paste(&mut self, confirmed: bool, window: &mut Window, cx: &mut Context<Self>);
    pub fn paste(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>);
    pub fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>);
    pub fn input_handler(&self) -> TerminalInputHandler;
    pub fn set_passthrough(&mut self, passthrough: bool, cx: &mut Context<Self>);
    pub fn passthrough(&self) -> bool;
    pub fn scroll_pages(&mut self, pages: i32, cx: &mut Context<Self>);
    pub fn scroll_rows(&mut self, rows: i32, cx: &mut Context<Self>);
    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>);
    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>);
}

pub struct PendingPaste { pub text: String, pub reason: PasteRisk }
pub fn default_key_bindings() -> Vec<KeyBinding>;
pub const KEY_CONTEXT: &str = "SessionView";  pub const ALT_SCREEN_CONTEXT: &str = "alt_screen";
// actions: ScrollPageUp, ScrollPageDown, ScrollToTop, ScrollToBottom,
//          FocusBlocks, FocusTerminal, FocusNext, FocusPrevious
// ids:     root_id, terminal_id, status_id, jump_id, alt_screen_id, preedit_id (DocumentId);
//          rows_id, tail_rows_id, notes_id, chrome_id (BlockId)
// also:    SessionViewStats, FrameRecord, FrameBlock, FrameRows, sync_text, block_notes,
//          PLACEHOLDER_MARK, LIST_LABEL, TERMINAL_LABEL, ROWS_LABEL, ALT_SCREEN_LABEL, JUMP_LABEL
```

## 8. For the connection worker (WP M0-10)

1. Once per application: `cx.bind_keys(console_ui::session::default_key_bindings())`.
2. Implement `SessionTransport::send`: it must not block. It is called from a task on the UI
   thread, never from inside an update of the view, so it may call `SessionView::receive`.
3. Create the view on the UI thread:
   `cx.new(|cx| SessionView::new(document_id, Box::new(transport), SessionViewOptions { exec_env, ..Default::default() }, window, cx))`,
   put the entity into the pane, and focus it through `Focusable`.
4. Requests: `Document(Subscribe)` → `DocumentSubscribe`, every page of the latest request as
   `SessionMessage::Subscribed`; `Document(SetWindow)` → `DocumentSetWindow`;
   `Document(FetchRows(r))` → `BlockRows`, answered once with `Rows { request: r, response }`
   or `RowsFailed(r)` (error or timeout), never after a reset; `Input(bytes)` →
   `SessionInput`; `Resize` → `SessionResize`; `Action` → perform it (`Rerun`: insert the
   original command without submitting).
5. Deliver with `entity.update(cx, |view, cx| view.receive(message, cx))`, **in wire order**:
   `ConnectionReset` first on every new connection, and when a subscribe request times out.
6. Show the question for `pending_paste()`; answer with `confirm_paste(bool, window, cx)`.

From the review, for the wiring package:

- **One ordered inbound stream.** Row responses and deltas reach `receive` in the order the
  daemon sent them (contract C-1.2): one queue from the connection to the UI thread, not one
  per message kind.
- **An entity-to-worker queue that never drops or reorders input.** The view hands requests
  over in order; when the worker's queue is full, input bytes must wait or the connection
  must be reset, never be dropped or overtaken. Document requests may be coalesced only as
  the model allows (it sends each once).
- **Replay the last `Resize` at the start of every connection, before the subscribe.** The
  view sends a size once per settled size and not again after `ConnectionReset`; the
  transport keeps the last one (`SessionView::grid_size` has it too).
- **`Modes` after every subscribe and resubscribe**, from `SessionEvent.session.modes`
  (converted to `console_input::TerminalModes`), and whenever they change.
- **Unsubscribe when the transport is dropped** (`DocumentUnsubscribe`): dropping the view
  sends nothing itself (spec §4.5).
- **Block actions go to the pane's owner on the UI thread**: `SessionRequest::Action` is the
  user's request; the transport does not perform it on the worker.
- **Passthrough is exposed**: `SessionView::set_passthrough` / `passthrough`; the
  application's own bindings should carry `&& !passthrough` as the view's do.

## 9. Review round: what changed, and the expectations that changed with it

Fixed: header content is kept by its inputs, not by the revision (blocker 1); a size is
confirmed however long the drag (blocker 2); the cut-command rule is tested in the view, in
the unit and in the hostile property (blocker 3); mouse modes are withheld outside the alt
screen; the collapse toggle is taken out of the actions where it does nothing; passthrough;
typing from a header and while scrolled up; requests leave by a task; first height estimates
lose nothing; `cache_bytes` counts what its doc says; a dropped view and a hidden or
off-screen cursor have tests.

Expectations of existing tests that changed, each because a decision changed the behaviour:

| Test | Was | Is | Why |
|---|---|---|---|
| `flow::a_scripted_session_shows_what_the_model_says` | header content equals the chrome's content | equals it without `ToggleCollapse` | no toggle on a block the model does not collapse (decision 5) |
| `io::the_mouse_and_the_wheel_go_where_the_modes_say` | a mouse mode on the primary screen reports presses and the wheel | it reports nothing and the wheel scrolls the list; reports only on the alt screen | pane-relative cells are wrong in the block list (decision 4) |
| `io::focus_goes_from_the_list_…` | `x` on a focused header types nothing; `x` in the terminal at the start | Enter on a header does nothing (the `x` cases moved to `rules::typing_on_a_block_header_goes_to_the_terminal` with the opposite result) | typing returns to the terminal, and typing while scrolled up returns to the bottom, which would have removed the "jump to bottom" stop this test walks to (decision 7) |
| `io::focus_goes_from_the_list_…` | six stops after the header: the collapse toggle (emits nothing), then five actions | five stops: the actions; the toggle is not painted | the block has one row, the model does not collapse it, and the chrome now draws the toggle only when it is offered (decision 5, with the granted change in `blocks/header.rs`) |
| every test of `idle.rs` | no animation frame | also: `self_requested_frames` does not move | a bounded burst must not pass for rest (blocker 2) |
| `hostile::…` `check` | bounds only | also: offered actions, notes and trust follow the model's flags | blocker 3 |

No assertion was weakened. One new test was written too strictly and corrected before it was
committed: a trust downgrade may take two frames, not one, because the badge makes the
header taller (the first frame already shows it; `cache`'s unit test pins that).

Seeded defects of this round (one at a time): trust not compared; the size confirmation
under the cap; Copy command and Rerun offered for a cut command; the same forwarded; mouse
modes on the primary screen; the toggle always offered; typing does not jump; the blink of
an off-screen cursor. All eight failed tests at once.

## 10. Follow-up round after the second review (on `main` with `verification_lost` in place)

1. **A focus report is not typing.** `InputRequest::Send` does not say what made its bytes,
   so the view derives it: a send that ends with the encoder's own focus report
   (`console_input::encode_focus`), while the session has focus reports on, is a report and
   does not return the pane to the bottom. Mouse reports need no test of their own: they
   are sent on the alt screen only. Requested from `console_ui::input`: a kind on
   `InputRequest::Send` (`Key`, `Text`, `Paste`, `Mouse`, `Focus`), so that the kind is
   stated instead of derived.
2. **From the chrome, only text is typing** (`view::types_text`): a printable key, alone or
   with Shift, and a paste go to the terminal with the focus. Chords with Control, Alt or
   the platform key, a modified Enter, and keys that type nothing do nothing there.
   Text typed with AltGr or Option counts as a chord there.
3. **Trust, in place.** The trust tests assert the in-place path: no request goes out, no
   revision changes, the view stays live, and the frame after the delta shows "unverified".
   A status line (`trust_status_id`, a status node named by its text) gives the reason from
   `DocumentView::verification_lost` while the model has it; after a reconnect answered with
   a snapshot the lasting reason is the session's info, which the wiring package supplies.
   `trust_epoch` is not added to the reuse key: the label itself is compared for every
   block on screen at every frame, which is stricter, and nothing else is derived from a
   label.
4. **Remembering blocks costs O(1) amortised.** A full list is tidied at most once per
   `max_blocks / 2` ids and otherwise drops its oldest id;
   `SessionViewStats::premeasure_queue_steps` counts the work, and a test holds it to three
   steps per id in the worst case (a full document whose blocks keep changing).

Expectation changed in this round:

| Test | Was | Is | Why |
|---|---|---|---|
| `rules::typing_on_a_block_header_goes_to_the_terminal` | `up` and `ctrl-c` on a header were sent to the session (`ESC [ A`, `0x03`) and moved the focus | they send nothing and leave the focus; a shifted letter and a paste are delivered | lead's decision: from the chrome only text is typing; Control+C on a header must not interrupt the shell |
| `rules::verification_lost_downgrades_every_header_on_screen` | passed by either path (forced snapshot or in place) | asserts the in-place path: no request, same revisions, live, reason in the status line | `main` applies the op in place |

Seeded defects of this round: a focus report counted as typing; chords forwarded from the
chrome; keys without text forwarded; the list tidied on every push. The second and the
fourth passed all tests at first; a unit case with platform-reported text for chords and a
worst-case phase in the cost test were added, and all four fail now.

Deviations that stand: plain End is the shell's key (Shift+End and typing return to the
bottom; differs from §7.2's wording); no mouse reports outside the alt screen; F6 leaves the
terminal for the block chrome.
