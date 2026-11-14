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
At most 8 frames in a row may do so (`MAX_FRAME_STREAK`), so a disagreement between this code
and the model cannot draw forever.

## 2. Caches

Per block of the last plan (`cache::BlockCache`, dropped when the block leaves the plan):

| What | Key | Notes |
|---|---|---|
| row snapshot (`Arc<GridSnapshot>`) | block revision, layout epoch, row range, which rows are loaded, columns | a cursor change copies the rows and keeps the snapshot revision, so the accessibility text is not rebuilt |
| shaping cache (`GridCache`) | one per region | the painter's contract: sharing one cache between regions would discard every other region's rows each frame |
| header content (`Arc<HeaderContent>`) | block revision, collapsed, row count | **closed blocks only**; a running block's content is derived on every frame (STATUS F-43) |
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
| Shift+PageUp/PageDown/Home/End | `SessionView && !alt_screen` | scroll |
| F6 | `SessionView && !alt_screen` | focus the first block header |
| PageUp/PageDown/Home/End, Tab, Shift+Tab, Escape | `SessionView && !TerminalInput` | scroll; next/previous stop; back to the terminal |

Plain paging keys, Tab and Escape in the terminal are the session's.

**Focus.** The block chrome is *not* inside `TerminalInput::element` (its child must not be
focusable): the chrome is painted after the terminal, as siblings. A header that had the
focus and leaves the screen gives the focus back to the terminal (`on_focus_lost`).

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
| view caches | 4,263 B | 4,361 B |
| time per steady frame (indicative) | 1.1 ms | 1.4 ms |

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
2. **`console_render::document`: `AltScreenView::revision: u64`**, raised by every patch.
   *Workaround:* a counter raised on every delta and subscribe response.
3. **`console_render::document`: collapsing a block below the limit**, for example
   `set_collapsed(block, Option<bool>)`. Today `ToggleCollapse` changes nothing for a block
   that would not collapse by itself.
4. **`console_ui::input` (M1-14): `TerminalInput::set_tab_stop(bool)`.** GPUI reads
   `tab_stop` from the tracked copy of the focus handle, which is private. Without it the
   terminal is not a tab stop: Shift+Tab from the first header wraps to the last control.
5. **`console_ui::input`: an origin for the cell grid**, for example
   `set_grid_offset(Point<Pixels>)`. Mouse cells are relative to the pane; in the block list
   the active block's screen does not start at the pane's top. Exact on the alt screen.
6. **`console_ui::blocks` (M1-11): `CommandHeaderModel::command_truncated: bool`**, so the
   header does not offer Copy command and Rerun for a cut command. *Workaround:* the view
   removes the two actions from the built `HeaderContent` and drops the action if it arrives.
7. **Contract C-1.2: `BlockInfo.fallback_text`** (spec §8.2). Without it an error block shows
   the kind id only.

## 6. Open design points

- F6 as the default key that leaves the terminal for the block chrome (TUI programs use F6).
- Typing while a header has the focus goes nowhere; Escape returns to the terminal.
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
2. Implement `SessionTransport::send`: queue and return; never call `SessionView::receive`
   from inside it.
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
   `Delta` frames and row responses in the order the daemon sent them; `Modes` from
   `SessionEvent.session.modes`; `ConnectionReset` first on every new connection, and when a
   subscribe request times out.
6. Show the question for `pending_paste()`; answer with `confirm_paste(bool, window, cx)`.
