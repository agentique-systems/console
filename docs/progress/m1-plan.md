# M1 plan — Notebook vertical slice (Windows)

Date: 2026-11-19. Spec `docs/spec/Console_Specification_v2.1.md` §17:

> One surface in one window: PowerShell, Windows PowerShell, bash (Git Bash), and cmd kernels in
> session hosts; input editor with history and kernel completion; command cells, live cells,
> alternate screen, background output; finished output persisted and reflowed; GUI exit and
> reconnect. *Exit:* Scenarios A, C, D, E, F, G pass on Windows; M-02, M-03, M-05 measured.

## Starting point (gap inventory, 2026-11-19)

M0 built the parts separately; M1 connects them.

- **Protocol:** C-2.0 defines queries, document and kernel operations, input, subscriptions,
  fetches and streams. Completion and history requests are not defined (C-2.1). The daemon serves
  only `daemon_status` and `stop_daemon`; everything else is answered `Unsupported`.
- **Daemon:** handshake, op log, byte-bounded client queue (`outlet.rs`), host link
  (`hosts/`, used only by tests). No kernel manager, document service, store wiring, or sync.
- **Session host:** reliable output, credit, screen coalescing, DEC 2026, resize, interrupt,
  paste sanitising — **Raw level only**. No kernel channel, verified markers, run events,
  startup or background output. The key encoder of ADR-105 does not exist yet.
- **Kernels:** PowerShell 7 and 5.1 at Full level (`kernel.ps1` answers complete, is-complete,
  add-history, render-prompt); bash Full on POSIX. Prompt level (cmd, Git Bash) exists nowhere.
- **Store:** documents, cells, runs, output chunks and line index, crash-safe. No Console
  history table; synchronous API (the daemon needs a store thread, §6.4).
- **GUI:** dev window with daemon status; Spike I's input editor in
  `console-ui/examples/text_input`; v1 viewport and height index in `console-render` to port.
  `console-text`, `console-document-view`, `console-sync` do not exist.

## Decisions taken by the lead for M1

1. **High-rate requests get sequenced operation IDs.** Input, resize, and pane state keep §7.5's
   at-most-once rule, but their IDs are a client stream plus a counter, so the daemon keeps one
   number per stream instead of one entry per keystroke (steady typing would otherwise hit
   `QuotaExceeded`). (C-2.1.)
2. **Completion never blocks a run.** 150 ms deadline, late answers dropped, never while a run
   is in progress (§4.8). The kernel warms its completion system once when idle after start, so
   the first Tab does not stall (M0-25 measured 0.6–1.3 s on this PC, tens of seconds on a cold
   disk). A run submitted during a completion waits for it to end or be abandoned.
3. **PowerShell history reaches other terminals.** The kernel adds each run's text through
   PSReadLine's own `AddToHistory` when PSReadLine is loaded (its history file and save
   settings apply), otherwise `Add-History` only (§3.3).
4. **Git Bash and cmd run at Prompt level** (ADR-102): text pasted then Enter, boundaries from
   prompt markers, shown with an "unverified" label (§4.9); cmd's exit status is `Unknown`.
5. **M-02 and M-03 are measured on an EC2 desktop** (software rendering, no GPU) and recorded as
   indicative. A GPU instance needs the human's approval; the question is put at M1 exit with
   the numbers in hand.

## Work packages

Review = independent Opus review (risky code per the kickoff); otherwise lead check plus gates.

| WP | Title | Model | Depends | Review |
|---|---|---|---|---|
| M1-01 | Contract C-2.1 and host protocol 1.1: completion and history requests, input ordering instead of op IDs, "cleared here", `KernelSession::restore`, unverified run flag | opus | — | yes |
| M1-02 | Session engine at Full level: kernel channel in `console-host`, verified markers, run events, startup and background output (2 s bursts), host-decided Interrupted, title and cwd, "cleared here", completion pass-through with deadline and warm-up, PSReadLine history | opus | M1-01 (completion part) | yes |
| M1-03 | Key encoder in `console-terminal` (ADR-105: legacy, application modes, modifyOtherKeys, mouse, focus, win32-input-mode), wired into the host's input path | opus | — | lead |
| M1-04 | Daemon core: store thread, kernel manager (§6.6), document service (cells, runs, queue, execution numbers, startup and background cells), first-run workspace from the default profile, M0-08 ordering rules, Console history table | opus | — (Raw hosts first, Full after M1-02) | yes |
| M1-05 | `console-text` and `console-document-view` (no GPUI): document model, line cache, height index, viewport, wrapping (port; fixes the flaky viewport proptest) | sonnet | — | lead |
| M1-06 | Farm for M1: trial builds downloaded to `%LOCALAPPDATA%\console-dev\try`; nvim, Python, Git for Windows on the Windows image; boot-time volume hydration (then drop the test pre-read); bake ID suffix; per-run S3 scoping | opus | — | yes |
| M1-07 | Daemon serving: `console-sync` publishers (snapshot, deltas, resume), line fetches, live screen relay with per-client coalescing, input routing (`PasteOrder`, size authority, debounce), completion relay, history queries | opus | M1-01, M1-04 | yes |
| M1-08 | GUI notebook surface: cells with status, finished output, live cells, alternate screen filling the pane, focus rules (Escape, click, Ctrl-C), follow mode; removes v1 GUI code (S10, S12) | opus | M1-05; M1-07 for the real daemon | lead + desktop screenshots |
| M1-09 | Input editor: Spike I port (IME, dead keys, system caret, accessibility), multi-line, history, completion popup, draft per pane; deletes `console-input` (S11) | opus | M1-01, M1-08 skeleton | lead |
| M1-10 | Prompt level: cmd and Git Bash (prompt markers, paste and Enter, unverified labels, Console's own path and history completion, MSYS2 Ctrl-C and type-ahead) | opus | M1-02 | yes |
| M1-11 | Exit: Scenarios A, C, D, E, F, G end to end on Windows EC2; M-02, M-03, M-05 measured; exit report | sonnet | all | lead |

## Order and trial builds

```
Phase 1 (now, 6 agents):  M1-01  M1-02  M1-03  M1-04  M1-05  M1-06
Phase 2 (after M1-01):    M1-07  M1-08  M1-09
Phase 3:                  M1-10 (after M1-02)   M1-11 (after all)
```

- **Trial 1** (after M1-07, M1-08, M1-09 first rounds): a PowerShell 7 notebook on the human's
  PC — commands become cells with status and output, interactive programs run live, closing
  and reopening the window loses nothing.
- **Trial 2:** Windows PowerShell, completion and history, full-screen programs.
- **Trial 3 (M1 exit):** Git Bash and cmd.

## Cost

EC2 estimate for M1: $30–50 (GPUI builds and desktop runs on Windows builders dominate;
M0 was ≈$15–20). Month-to-date at planning: $6.37 of $150.

## Not in M1

`console daemon status` (F-044, P1); fish and zsh completion (M3); Linux and macOS GUI runtime;
Narrator/NVDA listening pass (manual, offered to the human at M1 exit); GitHub CI run (needs
push authorisation).
