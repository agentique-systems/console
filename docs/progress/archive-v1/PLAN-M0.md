# PLAN — Milestone 0: Foundations and feasibility

Source: spec §16 M0, §21 checklist. Contract version C-0.1. Status lives in `STATUS.md`.

## Deliverables → work packages

| Spec M0 deliverable | WP |
|---|---|
| Repo with contributor setup (`cargo xtask`, `.gitattributes`, bootstrap), lint/format, `cargo deny` | M0-L1, M0-09 |
| CI on Windows, Linux, macOS (+ WSL2 runner decision) | M0-09 (workflow written; cannot run without a push — ADR-012 Q1) |
| GPUI pinned skeleton on all backends; GPUI accessibility check | M0-L4, M0-07 (Windows run; Linux/macOS source evidence) |
| Daemon skeleton with autostart and detachment | M0-02, M0-06 |
| Local-endpoint abstraction (Unix sockets and named pipes) | M0-L3 (abstraction), M0-01 (transports) |
| Protobuf handshake | M0-L3, M0-06 |
| Benchmark harness | M0-08 |
| VT-library comparison → ADR-011 | M0-03 |
| ConPTY build selection → ADR-015 | M0-04 |
| First ADRs incl. ADR-012 | lead (010, 012, 016, 017, 018 done) |
| Domain IDs and lifecycle invariants as tests (§21) | M0-L2, F-2 (domain v0.2) |
| Schema migration and backup/restore tests (§21) | M0-05 |

## Work packages

| WP | Agent | Goal | Owned paths | Needs | Provides |
|---|---|---|---|---|---|
| M0-01 | crate-implementer | Local endpoint transports + framed I/O | `crates/console-platform/src/ipc/**`, `tests/ipc*` | C-0.1 | `console_platform::ipc` |
| M0-02 | crate-implementer | Dirs, single instance, detached spawn (incl. job escape) | `crates/console-platform/src/{dirs,instance,spawn}*`, `tests/{dirs,instance,spawn}*`, `tests/proc/**` | C-0.1 | `Dirs`, `InstanceLock`, `spawn_detached` |
| M0-03 | crate-implementer | VT-library comparison spike | `crates/console-terminal/**`, `docs/progress/spikes/M0-03-*`, `docs/decisions/ADR-011-*` | — | adapter trait draft, ADR-011 (Proposed) |
| M0-04 | crate-implementer | ConPTY pinned vs in-box evaluation | `crates/console-pty/**`, `xtask/src/conpty.rs`, `docs/progress/spikes/M0-04-*`, `docs/decisions/ADR-015-*` | — | `cargo xtask conpty`, `console_pty::conpty`, ADR-015 (Proposed) |
| M0-05 | crate-implementer | Store skeleton + file semantics | `crates/console-store/**`, `crates/console-platform/src/fs.rs`, `tests/fs*` | C-0.1 | `console_store`, `console_platform::fs` |
| M0-06 | crate-implementer | `consoled` + `console-client` + toy resource | `apps/consoled/**`, `crates/console-client/**` | 01, 02 | daemon binary, client library |
| M0-07 | ui-implementer | GPUI window skeleton, headless tests, AccessKit check | `crates/console-ui/**`, `apps/console/**`, `docs/progress/spikes/M0-07-*` | M0-L4 | `console_ui::run`, `RootView`, test pattern |
| M0-08 | test-hardener | Benchmark harness + protobuf delta benchmark (M-03 budget) | `benchmarks/**` | C-0.1 | machine-info recorder, baseline format, first numbers |
| M0-09 | crate-implementer | `cargo xtask hygiene|ci|bootstrap` + CI workflow | `xtask/src/{hygiene,ci,bootstrap}.rs`, `.github/**` | — | hygiene checks (§11.4, §11.1 r4, §12 graph), 3-OS workflow |
| M0-10 | ui-implementer | GUI ↔ daemon: toy resource view, reconnect | `crates/console-ui/**`, `apps/console/**` | 06, 07 | M0 exit criterion 1 (Windows) |
| M0-11 | test-hardener | Daemon harness: GUI-kill survival, job breakaway, reconnect, idle exit | `integration-tests/**` | 06 | Spike C groundwork, M0 exit evidence |

## Dependency graph (wide, two levels)

```text
C-0.1 ─┬─ M0-01 ─┐
       ├─ M0-02 ─┴─ M0-06 ─┬─ M0-10 (also needs M0-07)
       ├─ M0-07 ───────────┘└─ M0-11
       ├─ M0-03   M0-04   M0-05   M0-08   M0-09   (independent)
```

## Waves (4 code-writing workers, 1 build slot; refill as each finishes)

1. M0-01, M0-02, M0-04, M0-07
2. M0-03, M0-05, M0-08, M0-09 (each starts when a worker slot frees)
3. M0-06 (after 01 + 02), then M0-10 and M0-11

Each finished WP: reviewer → fixes (max 2 rounds) → `git merge --no-ff` → `ci-gate` → remove
worktree and branch → STATUS.md.

## M0 exit criteria and how each is evidenced

| Criterion (spec §16) | Evidence on this machine |
|---|---|
| GUI and daemon communicate and reconnect to a toy resource on Windows, Linux, macOS | Windows: M0-10 + M0-11 tests. Linux/macOS: compile-checked non-GUI crates; pending CI (ADR-012 Q1). |
| Tests run headless on all three | Windows: nextest under the gate. Others: pending CI. |
| Release builds are reproducible | Lead, F-3: two release builds of `consoled`, compare hashes (Windows). |
| Fresh Windows machine can clone, build, test, run a dev instance | `cargo xtask bootstrap` + README steps (M0-09); verified in a clean clone directory. |
| VT library ADR accepted | M0-03 → ADR-011. |
| GPUI AccessKit status confirmed per platform | M0-07 report. |

## Milestone gate

`ci-gate` on default members + `-p console-ui -p console`; Linux and macOS `check` of the
platform-neutral crates; two parallel reviewer audits (spec coverage/invariants;
security/resources/performance); tag `m0-complete`.
