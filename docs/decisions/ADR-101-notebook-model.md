# ADR-101: The user model is a notebook of cells; terminal grids exist only in live cells

Status: Recorded 2026-11-18 (D-01, spec §19.1). Validation by scenarios is **pending** (M1 and later).
Spec: §1.2, §2.2, §2.3, §3.2–§3.6, §4.5, §5.3, §18 (Scenarios A–I)
Replaces: ADR-021 (segmentation rules) and ADR-022 (one screen per session), deleted with this
record; their verdicts are in `docs/progress/salvage.md` §4.

## Context

Console is a notebook, not a terminal with decorations. The earlier architecture (spec v1.2)
modelled a terminal grid cut into "blocks" by prompt markers (ADR-021) and kept one VT screen
per session cleaned at region boundaries (ADR-022). Spec v2.0 changes the model: Console owns
command input, so a command's text, boundaries and exit status are known by construction and
never recovered from what is visible on screen (§4.5 rule 4).

## Options

1. **A terminal grid with annotations.** One scrolling screen; markers draw boundaries over it.
   Rejected in §19.1: boundaries and command text would again be inferred from the screen.
2. **A block stream where each command gets its own terminal screen.** Rejected in §19.1: one
   emulator per command, and a screen per block that must be cleaned and reconciled.
3. **A notebook (chosen).** Surfaces own documents of cells; command cells have runs; terminal
   grids exist only in live cells.

## Decision

The user model is a notebook (§2.2, §2.3):

- A **surface owns its document**; a kernel session is bound to a surface and never owns a
  document. Restarting a kernel binds a new kernel session to the same surface (§2.2).
- Cell kinds are `Command`, `Markdown`, `Output`, `System`, and later `Agent` (§2.3). A command
  cell has runs, executed one at a time per kernel session (§3.6); finished output is a list of
  immutable logical lines (§7.4).
- A terminal grid exists only for a live run: the session host's one emulator holds the
  screen, cleared when a run starts, and holds only that run's output (§5.3).
- Run boundaries and exit status of a Full-level run come from the kernel protocol (ADR-102),
  never from prompts or standard markers (OSC 133, OSC 7, OSC 9;9; §4.3).

What survives from ADR-021: its rule that a Prompt-level run's exit status is unknown and its
text is never inferred is now §3.4 `Unknown` and §4.2 Prompt level. What survives from ADR-022:
the facts about which terminal modes persist and which state is reset between runs live in
the emulator adapter (ADR-103), not in a segmentation layer.

## Consequences

- There is no "block" type. The old `console-blocks` and `console-mux` crates were deleted in
  M0 (`docs/progress/STATUS.md`, M0-09); segmentation code is not carried into M1.
- The contracts in C-2.0 (`console-domain`, `docs/protocols/client.md`) encode the model:
  revisions on document edits, at most 10,000 runs per cell (a bound the spec does not set;
  `docs/progress/wp/M0-02.report.md`), drafts keyed by pane.
- Scenario failures are fixed within the model (§19.1 "If validation fails").

## Validation

**Pending.** D-01 is validated by Scenarios A–I (§18). M1's exit requires A, C, D, E, F, G on
Windows (§17). Nothing in M0 runs a scenario. What M0 does show, as supporting evidence only:

- The model is expressible and enforced in the contracts: `console-domain` and
  `console-protocol` pass 257 tests (Windows, nextest, M0-02 report); the store enforces the
  document invariants in the database (schema v1, 119 tests, M0-08 report; Windows).
- A run's screen can be reset and verified blank after each run, with modes kept (Spike V,
  `finish_run` tests, 219 of 219 `console-terminal` tests on Linux arm64 and Windows EC2;
  `docs/progress/spikes/V.md`).
- The session engine ran a Raw-level kernel's whole life end to end through a host process
  (Spike H, `docs/progress/spikes/H.md`). Full and Prompt levels are not yet wired (M1).
