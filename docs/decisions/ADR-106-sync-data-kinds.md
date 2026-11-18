# ADR-106: Sync has three data kinds; finished output is immutable logical lines fetched by clients

Status: Recorded 2026-11-18 (D-06, spec §19.1). Two points below are **spec clarifications
adopted by default and awaiting the product owner** (STATUS, open question 2). Scale validation
(Spike S) is **pending M3**.
Spec: §2.2, §3.6, §5.3, §7.3, §7.4, §7.5, §8.2, §10.2, §10.3
Evidence: `docs/protocols/client.md`, `docs/protocols/host.md`; `docs/progress/wp/M0-02.report.md`;
`docs/progress/wp/M0-08.report.md`; `docs/progress/spikes/H.md`

## Context

A client must show a document of up to 10,000 cells and a run's output of up to millions of
lines without the daemon laying text out per client width, and without IPC volume proportional
to output rate (§7.4).

## Options

1. **The daemon lays text out per client width** (rejected in §19.1): cost and state per client
   and per width; reflow on every resize.
2. **Three kinds of data, each with the simplest mechanism that fits (chosen):**
   1. document metadata: small, ordered, replayable: snapshot then ordered deltas with
      per-document sequence numbers;
   2. output lines: append-only and immutable: fetched by range, cached by `(source, index)`,
      never pushed;
   3. live screens: mutable, latest wins: subscribed per visible live run, coalesced.

## Decision

Sync has exactly these three kinds and nothing else (§7.4). As implemented in contract C-2.0
(client protocol 2.0; `docs/protocols/client.md`):

- **Metadata:** `subscribe_document` (optionally `resume_after`); snapshot pages (`more` on all
  but the last) then deltas, or only the deltas after `resume_after`. Each `delta` has the next
  per-document sequence number (+1, no gaps) and an ordered list of changes. Applying them to a
  snapshot with `console_domain::document::Document::apply` reproduces the daemon's document.
  Run metadata carries the output size: line segments, bytes, longest logical line in cells,
  first line still kept.
- **Output lines:** `fetch_output` by `(source, first_line, max_lines)`. Lines are immutable
  (text, style runs by byte length, OSC 8 link annotations, width in cells).
- **Live screens:** `subscribe_screen(run)`: a `screen` update with `reset` (blank screen of the
  terminal size, then rows), then updates with changed rows, cursor, modes (reverse video,
  mouse tracking, bracketed paste), alternate-screen flag, and title and working directory when
  they change; validated on receipt (rows and cursor within the screen, title at most 1,024
  characters without control characters, valid paths). Slow clients get coalesced updates.
- The same three kinds apply between session host and daemon: `output` lines as reliable
  messages, `screen` as latest-wins (`docs/protocols/host.md`).

### Two clarifications the spec is silent on (adopted by default, STATUS open question 2)

1. **Line indexes count segments.** A logical line longer than 16 KiB is carried as several
   lines, each but the last flagged `continues`; a client joins them for wrapping, copy and
   search. Reason: memory is bounded per frame and per chunk (§10.3, §7.2 frames of at most
   1 MiB) and a pathological line must not break either. The session host cuts at cluster
   boundaries into segments of at most 16 KiB (`console-session` `convert.rs`); the store's line
   index counts segments (ADR-108).
2. **Background and startup output are fetched by cell.** `fetch_output`'s source is a run, or
   the cell that holds background output (§4.5 rule 2) or kernel startup output (§4.4 item 7),
   because those lines belong to no run.

## Consequences

- The daemon never lays text out for a client; finished output is wrapped by each client at its
  own width (§8.2). A finished run is transferred at most once per client and cache.
- Viewport-sized IPC: a client subscribes to screens only for visible live runs and fetches only
  visible ranges plus a margin.
- A Raw run gets no `run_finished`; its output ends with the kernel (H.md finding 1).
- Daemon rules from the store review (STATUS "Facts for every brief"): publish a run's pending
  lines before the delta that finishes it, and every writer of a kernel session before
  `set_acked_seq`.
- "Cleared here" markers in `output` are a C-2.1 candidate with `KernelSession::restore`.

## Validation

- **Sync convergence and reliability, property tests (Windows, M0-02; Linux and Windows EC2,
  M0-10).** C-2.0: 257 tests in `console-domain` and `console-protocol` (Windows, nextest);
  `host::ReliableReceiver` and the credit property test
  `credit_stays_within_its_window_and_never_stalls` (random message sizes up to a frame, random
  consumption, reconnects). Engine property test, 48 cases (`console-session`): random
  interleavings of feeds, deliveries, acks, credit returns, input with repeated sequence
  numbers, resizes, watches and reconnects: every line once and in order, input at most once and
  in order, credit and budget never exceeded, screens only while watched. Its one failure was in
  the model, not the engine.
- **End to end:** 20 busy hosts, daemon hard-killed, new daemon resumes from its store: every
  line once and in order, resent lines identical to stored ones (Windows EC2, in-box ConPTY, and
  Linux arm64 EC2, 2026-11-17, debug builds; H.md).
- **Codec per hop** (ADR-107): 50-row screen update about 100 µs; 64 KiB of lines 0.44–0.49 ms.
- **Store line index:** 100,000 lines written in 218 ms; 1,000-line reads 627 ms (Windows, debug,
  M0-08 report; the 627 ms figure is as reported, its unit of work is not further specified there).
- **Pending:** Spike S (10,000 cells, 1,000,000 lines in one surface, 20 surfaces of 100 MB:
  M-06, M-08, M-10; flat IPC volume during floods; fetch latency for distant history) runs in M3.
  M0 contains no evidence about a client-side fetch cache or viewport subscriptions.
