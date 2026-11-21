# M2 plan — Workbench (P0 complete on Windows)

Date: 2026-11-20. Spec `docs/spec/Console_Specification_v2.1.md` §17:

> Workspaces, views, sidebar, splits, palette, lifecycle actions, kernel restart, search, budgets
> and pruning, daemon crash and upgrade survival, SSH. *Exit:* all P0 requirements pass on
> Windows; Scenarios H, L, M, O, R pass; a realistic workflow (API server, tests, shell, notes)
> survives GUI restart and daemon restart without losing a process.

## Starting point (end of M1)

One window, one pane, one notebook surface on the real daemon: Full-level PowerShell 7 and 5.1,
Prompt-level cmd and Git Bash, live cells, alternate screen, completion and history, reconnect
after GUI and daemon restart. The daemon already keeps workspaces, views, surfaces, and layouts in
the store (C-2.0 defines their operations; M1 serves only what one surface needs).

P0 requirements not yet met (§16): F-014 workspaces/views/sidebar/splits/resize/focus, F-015
layout persistence, F-016 lifecycle actions, F-017 kernel restart (daemon done, GUI action
missing), F-018 palette and full keyboard operation, F-019 search including output not loaded,
F-020 budgets/pruning/memory model, F-022 SSH and untrusted output; F-013 upgrade survival
(crash survival done in M1-04).

## Lead decisions for M2

1. **Contract C-2.2 first and small:** search requests (within a cell and a surface, including
   output not loaded; cross-surface search is P1), and the KeyEvent fields M1-03 asked for
   (`shifted`, Windows virtual key, modifier and media keys). Workspace, layout, and lifecycle
   operations already exist in C-2.0.
2. **Search index in the store:** SQLite FTS5 over output lines, written with the lines, removed
   in the same transaction as pruned or cleared output (§10.5); ephemeral surfaces are never
   indexed.
3. **Upgrade survival without an installer:** versioned binary directories in the dev layout and
   the trial package, a daemon that serves the previous host protocol major, and the GUI's
   *Keep it running* / *Restart the engine* offer (§6.8). Installers stay in M4.
4. **Untrusted output (§12.2):** no echo-back replies (CSI 20t/21t off, no DECRQSS of
   program-set state), OSC 52 write asks once per kernel session and read is denied, kitty
   graphics file transmission rejected, links open only on user action. SSH tested against a
   real `sshd` on a Linux builder and from the Windows builder.

## Work packages

| WP | Title | Model | Depends | Review |
|---|---|---|---|---|
| M2-01 | Contract C-2.2: search, KeyEvent additions, OSC 52 clipboard request and decision (lead addition) | opus | — | yes |
| M2-02 | Daemon workbench: workspace/view/surface/layout serving, lifecycle rules (§3.10), several surfaces with kernels, layout persistence | opus | — | yes |
| M2-03 | GUI workbench: sidebar, views, split tree with resize, several panes, focus navigation, undo, lifecycle dialogs, restart kernel | opus | M2-02 | lead + desktop |
| M2-04 | Command palette, keymaps, full keyboard operation (F-018) | opus | M2-03 skeleton | lead + desktop |
| M2-05 | Search: store index, daemon serving, GUI find in cell and surface | opus | M2-01 | yes (store) |
| M2-06 | Budgets, pruning, memory model; Scenario H; M-08 flood | opus | — | yes |
| M2-07 | Upgrade survival: versioned binaries, previous host protocol, engine offer; Scenario R | opus | — | yes |
| M2-08 | Untrusted output and SSH: §12.2 defenses, Scenario O | opus | — | yes |
| M2-09 | M1 carry-overs: flaky serving test, §12.4 elevation check, macOS libsqlite3 cross-check, DECBKM | sonnet | — | lead |
| M2-11 | Output flood to 50 MB/s (M-08) without weakening durability: credit apart from acknowledgement, append in place, host-side speed | opus | M2-06 | yes |
| M2-12 | C-2.2 end to end: OSC 52 clipboard (host → daemon decision → GUI prompt and write), 2.2 keys never to older hosts, GUI fills `shifted`/`windows_vk` | opus | M2-01, M2-03 | yes |
| M2-13 | Git Bash Prompt level: no `[200~` after a resize, a redrawn prompt is no output cell (found by M2-03's desktop runs) | opus | — | lead |
| M2-14 | Store follow-ups: bounded index steps (slowest 143 ms), M-08 toward 50 MB/s (I/O thread, ADR-114 step 3) | opus | M2-05, M2-11 | yes |
| M2-15 | The window under a flood: a client never slows ingestion, typing during a flood, find near the end, cell start/end navigation (Scenario H's window part) | opus | — | yes |
| M2-16 | M-08 to 50 MB/s: session host data path; stable reference volume (`--scratch-volume`) | opus | — | yes |
| M2-10 | Exit: Scenarios H, L, M, O, R; realistic workflow across GUI and daemon restarts; P0 checklist; exit report | sonnet | all | lead |

```
Phase 1:  M2-01  M2-02  M2-06  M2-07  M2-08  M2-09
Phase 2:  M2-03 (after M2-02)  M2-05 (after M2-01)  M2-04 (after M2-03 skeleton)
          M2-11 (after M2-06)  M2-12 (after M2-01 and M2-03)
Phase 3:  M2-10
```

Trial builds: after M2-03 (several notebooks side by side, sidebar), after M2-04/M2-05
(palette, search), and at M2 exit.

## Cost

EC2 estimate: $40–60 (more desktop runs and a flood benchmark). Month-to-date at planning:
see STATUS "Cost".
