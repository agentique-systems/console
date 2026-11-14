# ADR-022: One VT screen per session, cleaned at each region boundary

Status: Accepted by the lead (2026-11-14), **flagged for the human** (STATUS Q8): it implements
the intent of spec §5.5 item 1 but not its literal wording · Spec: §5.3, §5.5 items 1, 2, 4, 6,
§5.7 · Related: ADR-011 (VT library), ADR-021 (segmentation rules)
Origin: WP M1-13 (`console_blocks::engine`) report and review.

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
block's row store and then **cleans the grid** by feeding a fixed sequence to the same screen:
save cursor, reset attributes, reset the scroll region, erase the display, restore cursor,
reset origin mode, home the cursor.

After the clean, everything §5.5 requires of a fresh state holds: the grid is blank, the cursor
is at (0, 0), wrap-pending is off, the scroll region is the whole screen, origin mode is off.
The engine verifies this after every clean and reports a diagnostic if it does not hold.

"No reaching back" (§5.5 item 2) holds by construction: rows are copied into the store before
the clean, the VT library's own scrollback is emptied after every piece of input, and no
sequence can bring a previous region's rows back onto the grid.

### What persists across a region boundary, and what does not

| Persists (session state) | Reset at the boundary (region state) |
|---|---|
| Input modes: bracketed paste, mouse modes, focus reporting, application cursor and keypad | Grid content and cursor position |
| The kitty keyboard flag stack | Scroll region (DECSTBM), origin mode |
| The pen (SGR state) the shell left set | Wrap-pending state |
| Cursor visibility and style | |
| Character sets and shift state, tab stops, insert mode, auto-wrap, line-feed mode | |
| The title and its stack | |

Known differences from a new screen object, accepted:

- **Saved-cursor slot.** The clean uses save/restore cursor, so the slot a program saved in an
  earlier region is overwritten. A restore-cursor in the next region goes to the previous
  region's final cursor position on the blank grid, with the boundary pen — not to the
  program's own saved position, and not to home. Save and restore inside one region are
  unaffected; prompt and typed input are one region.
- **Repeat character (REP).** The VT library does not reset its preceding-character slot, so
  `CSI b` as the first thing in a region repeats the previous region's last character.
- The persisting items in the left column above: a new screen object would reset them, a real
  terminal does not. Persisting is the behaviour a shell and its user expect.

### Rules that go with it

- **Rows kept at hand-over.** Rows through the last non-blank row or the cursor row are kept; a
  blank cursor row at the end is dropped; blank rows above the cursor stay. The store is sealed
  at every hand-over except scroll-off, so a long soft-wrapped line stays one logical line.
- **Erase display.** ED 2 during a command drops the visible rows of that block and keeps its
  history; ED 3 also clears its history (spec §5.5 item 4; xterm's behaviour, not Windows
  Terminal's, which moves erased rows to scrollback). A full reset (RIS) counts as a clear.
- **A region opens with its first byte that shows or moves something**; mode changes, SGR, and
  titles alone open no block, so ConPTY start-up noise and mode-only prompts create nothing.
  Cursor-only bytes must not create an empty block either (fix in WP M1-13 round 1).
- **Change hints are coalesced per `feed` call** and are in PTY-width rows; they must cover
  every row whose content at that width may differ from what a client read before
  (property-tested after round 1).

### The second parser

To act at the exact byte position (spec §5.3), the engine runs a small watcher that follows the
VT library's parser rules and nominates the positions of alt-screen switches, ED 2/3, RIS,
titles, and bell; for alt-screen switches the screen's own state is the authority. The watcher
hard-codes the rules of the VT library version in use. This is accepted for the
`alacritty_terminal` backend with a differential property test (watcher against screen on
arbitrary bytes). It **must be replaced** — by position-stamped effects reported by `VtScreen`
and a `clean_primary()` operation with specified saved-cursor behaviour (STATUS F-40) — before
any upgrade of the VT library or its parser, and before the Ghostty backend is paired with the
engine (ADR-011's re-decision before M4).

## Alternatives considered

- **A new screen object per region with mode replay.** Matches the wording; needs a complete,
  maintained inventory of every mode, stack, and charset state, and any omission is a silent
  input-encoding bug. Rejected.
- **A new screen object per region, modes tracked by the engine only.** The screen's replies
  (for example to mode queries) and its own mode-dependent behaviour would disagree with the
  engine's view. Rejected.

## Consequences

- The compatibility matrix gains two entries: restore-cursor across a command boundary, and REP
  as the first sequence of a region.
- The spec's wording in §5.5 item 1 ("a fresh VT state") should be read as "a clean grid with
  the cursor at (0, 0); session modes persist". A spec erratum is proposed to the human.
- `VtScreen` gains requirements (F-40) that the Ghostty backend must also meet.
