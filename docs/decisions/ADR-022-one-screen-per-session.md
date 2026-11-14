# ADR-022: One VT screen per session, cleaned at each region boundary

Status: Accepted by the lead (2026-11-14; revised the same day after the second review of WP
M1-13), **flagged for the human** (STATUS Q8): it implements the intent of spec §5.5 item 1 but
not its literal wording · Spec: §5.3, §5.5 items 1, 2, 4, 6, §5.7 · Related: ADR-011 (VT
library), ADR-021 (segmentation rules)
Origin: WP M1-13 (`console_blocks::engine`) report and two reviews.

## Context

Spec §5.5 item 1: "When a command starts, its output region gets a **fresh VT state** sized to
the PTY, with the cursor at row 0, column 0." Read literally, every region gets a new screen
object. A new screen object starts with every terminal mode at its default. But modes outlive
regions: a shell enables bracketed paste, a mouse mode, or the kitty keyboard protocol at its
prompt and expects them to hold while the next command runs and when the next prompt appears.
With a new screen per region those modes are silently lost, input is encoded wrongly, and no
later byte restores them. Replaying modes into each new screen needs a complete list of modes
and stacks, kept in step with the VT library for ever.

## Decision

The session engine keeps **one VT screen for the primary grid per session** (plus the VT
library's alt screen) and, at each region boundary, hands the region's remaining rows to its
block's row store and then **cleans the grid** by feeding a fixed sequence of eight controls to
the same screen: save cursor, reset attributes, reset the scroll region, erase the display,
restore cursor, reset origin mode, home the cursor, save cursor.

After the clean, everything §5.5 requires of a fresh state holds: the grid is blank, the cursor
is at (0, 0), wrap-pending is off, the scroll region is the whole screen, origin mode is off.
The engine checks the cursor position after every clean and reports a diagnostic if it is not
home; the other properties follow from the sequence and are covered by tests.

"No reaching back" (§5.5 item 2) holds by construction: a region's rows are copied into its
store before the clean, and outside the alt screen the VT library's own scrollback is emptied
after every piece of input, so no sequence can bring a previous region's rows back onto the
grid. While the alt screen is shown, the hidden primary grid keeps its scrollback (a resize
reflows it and may move rows in or out of it); those rows have not been handed to any store
yet, and they are handed to the grid's owner when the alt screen is left.

### What persists across a region boundary, and what does not

| Persists (session state) | Reset at the boundary (region state) |
|---|---|
| Input modes: bracketed paste, mouse modes, focus reporting, application cursor and keypad | Grid content and cursor position |
| The kitty keyboard flag stack | Scroll region (DECSTBM), origin mode |
| The pen (SGR state) the shell left set | Wrap-pending state |
| Cursor visibility and style | The saved-cursor position |
| Character sets and shift state, tab stops, insert mode, auto-wrap, line-feed mode | |
| The title and its stack | |

Known differences from a new screen object, accepted:

- **Saved-cursor slot.** The clean ends with a second save-cursor, so at every boundary the
  slot holds row 0, column 0 with the pen and character sets in force at the boundary. A
  restore-cursor in the next region, before that region saved anything itself, goes to the
  region's top-left corner with that pen — never to a position of an earlier region, and not to
  the program's own earlier save.
- **Repeat character (REP).** The VT library never clears its preceding-character slot (not
  even on a full reset), so `CSI b` as the first thing in a region repeats the last character
  printed before it.
- The persisting items in the left column above: a new screen object would reset them, a real
  terminal does not. Persisting is the behaviour a shell and its user expect.

### Rules that go with it

- **Rows kept at hand-over.** Rows through the last non-blank row or the cursor row are kept; a
  blank cursor row at the end is dropped; blank rows above the cursor stay. The store is sealed
  at every hand-over except scroll-off, so a long soft-wrapped line stays one logical line.
- **Erase display.** ED 2 during a command drops the visible rows of that block and keeps its
  history; ED 3 clears the block's history and leaves its screen (spec §5.5 item 4; xterm's
  behaviour, not Windows Terminal's, which moves erased rows to scrollback). A full reset (RIS)
  counts as ED 2.
- **When a region opens.** A command's region opens at its marker and owns the grid from
  there, so every line of its output is kept, blank lines included. Without a marker, a Prompt
  or GenericOutput region opens with the first byte that **draws**: a printable character, a
  repeat, a screen-alignment test, or anything that leaves a cell non-blank, including an erase
  with a non-default background (a coloured bar is output). Cursor movement and mode changes
  before that are applied to the grid but open no block; if a marker or an alt-screen switch
  arrives first, the grid is cleaned and they are gone, and rows they scrolled off are dropped.
  In practice: leading blank lines of unmarked output are kept while they are still on the
  grid when the first drawing byte arrives, and lost beyond that. ConPTY start-up noise and
  mode-only prompts create nothing.
- **Change hints** are coalesced per `feed` call, are in PTY-width rows, and mean "discard
  what you hold from `first_row` on and read again to the end". They cover every row of an
  **open** block whose content may differ from what a client read before; a resize hints every
  open block from row 0. **Closed blocks get no hint**: after a PTY width change, the layer
  that owns subscriptions (console-mux) tells each subscriber to lay closed blocks out again.
  A subscriber at a width other than the PTY's cannot use `first_row` directly; mapping rows to
  logical lines is that layer's job.

### The second parser

To act at the exact byte position (spec §5.3) and to bound the work of one call, the engine
runs a small watcher that follows the VT library's parser rules. It nominates the positions of
alt-screen switches, ED 2/3, RIS, titles, and bell (for alt-screen switches the screen's own
state is the authority), classifies every byte as silent, touching, or drawing, and prices
sequences for the work budget. It hard-codes the rules of the VT library version in use. This
is accepted for the `alacritty_terminal` backend with a differential property test (watcher
against screen on arbitrary bytes, covering alt switches, ED 2/3, and RIS; it must be extended
to the touch/draw classification). The watcher **must be replaced** — by position-stamped
effects reported by `VtScreen` and a `clean_primary()` operation with specified saved-cursor
and repeat-character behaviour (STATUS F-40) — before any upgrade of the VT library or its
parser, and before the Ghostty backend is paired with the engine (ADR-011's re-decision
before M4).

## Alternatives considered

- **A new screen object per region with mode replay.** Matches the wording; needs a complete,
  maintained inventory of every mode, stack, and charset state, and any omission is a silent
  input-encoding bug. Rejected.
- **A new screen object per region, modes tracked by the engine only.** The screen's replies
  (for example to mode queries) and its own mode-dependent behaviour would disagree with the
  engine's view. Rejected.

## Consequences

- The compatibility matrix gains entries: restore-cursor as the first action of a region goes
  to the region's top-left corner; REP as the first sequence of a region (also after a full
  reset); leading blank lines of unmarked output beyond one screen.
- The spec's wording in §5.5 item 1 ("a fresh VT state") should be read as "a clean grid with
  the cursor at (0, 0); session modes persist". A spec erratum is proposed to the human.
- `VtScreen` gains requirements (F-40) that the Ghostty backend must also meet.
- Duties of the session worker (console-mux): one thread per engine (it is not `Send`); loop
  `feed` and yield between calls; write replies after every call, and call `feed(&[])` to
  collect replies produced by `resize`, `tick`, or `session_ended`; sleep until
  `next_deadline`, then `tick`; call `session_ended` after the last byte; resize the PTY before
  the engine; bound the growth of an open block through the store; surface `VerificationLost`;
  never log OSC 7711 payloads.
