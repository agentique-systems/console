# Console — STATUS (blackboard; only the lead writes this file)

Updated: 2026-11-14 · Milestone: **M0 Foundations** · Plan: `docs/progress/PLAN-M0.md`
Spec: `docs/spec/Console_Specification_v1.2.md` · Contract version: **C-1.2**

## Resume here (lead)

1. Re-read this file and `PLAN-M0.md`. Briefs and reports are in `docs/progress/wp/`.
2. Check `git worktree list` and `git branch` for unmerged WP branches.
3. Keep up to 8–10 code-writing workers running (1 build slot; the human asked for more parallelism). Review → merge → gate → refill.
4. M1 research is in `docs/progress/research/M1-research.md`. Early M1 packages (M1-01, M1-02) run alongside M0.

## Open questions for the human (work continues meanwhile)

| # | Question | Default taken |
|---|---|---|
| Q1 | Spec v1.2 makes Linux and macOS tier-1 with gates on all three; only a Windows 10 PC exists and pushing is not authorised. How should parity be evidenced? (ADR-012) | Windows fully verified; Linux/macOS compile-checked (`check --target`), tests written, CI workflow prepared; rows marked `pending CI`. No parity claim. |
| Q2 | `wsl.exe --list` hangs (> 20 s) on this machine although Ubuntu (WSL2) and docker-desktop are registered. WSL2 work (M1: session host, Spike E part 2, Scenario N) needs it. Fix may need `wsl --shutdown`, which would interrupt Docker Desktop. | Not touched. WSL-dependent tests will skip with a visible reason until this is resolved. |
| Q3 | Disk: 33 GB free, 15 GB reserve → ~18 GB working budget. Admin-only improvements: Defender exclusions for the repo, `%USERPROFILE%\.cargo`, and `%LOCALAPPDATA%\console-dev`. Dev Drive is not available on Windows 10. | 1 build slot, 7 jobs, 4 workers. |
| Q4 | A rust-analyzer instance runs a workspace-wide, all-targets check on the main checkout outside the build slot (into the repo-local target directory, 2.1 GB so far, GPUI included). It competes for CPU, RAM and disk. If it is your editor: may I add a workspace rust-analyzer setting that scopes or disables check-on-save? | Left alone. |
| Q5 | The agent session runs **elevated** (High integrity). Spec §11.2: Console never runs elevated; permission and peer-check tests should be re-run from a normal shell before M0 exit. Can the session be restarted non-elevated at a convenient point? | Continue; flag affected evidence. |
| Q6 | (Resolved 2026-11-14.) The first M0-13 reviewer's full `nextest run -p console-platform` was denied by the session's permission system while the tests still killed by PID; the lead did not run it on the reviewer's behalf. After the fix round removed every kill-by-PID path, a second reviewer ran the full suite without a denial (330 passed). | The lead runs the normal merge gate; if a command is denied it stops and asks. |
| Q7 | **Microsoft Defender flags the PowerShell fix (WP M1-06).** The first fix for the nonce exposure (start PowerShell with `-NoProfile`, have the inline bootstrap load the profile files) is classified as `Trojan:Win32/ClickFix.ZZI!MTB`; Defender refused 27 test sessions at 21:49 on 2026-11-14 and logged two detections (command lines only; nothing quarantined; no setting touched). The worker stopped and tried no variants; the second reviewer's run raised no detection. Options: (1) investigate which construct triggers it and pick an unflagged form (needs test runs against the antivirus); (2) deliver the nonce outside the environment (pipe or file: the review found these weak or needing code that must itself pass the antivirus); (3) accept the gap for PowerShell and document it; (4) **rekey at hello** (from the second review): the environment nonce is only a bootstrap token; the integration script generates the real nonce in-process and announces it once, authenticated by the token; anything that inherited the token is useless afterwards, and a second announcement makes the session unverified. No change to how PowerShell is started, none of the suspected constructs, and it also covers the unix exposures (system start-up files, `/proc/<pid>/environ`). | No new PowerShell launch text is run on this machine until the human answers. The branch keeps the launch that never raised a detection; the gap (programs started by a PowerShell profile inherit the nonce) is pinned by a test. **Lead's recommendation: option 4**, drafted as an ADR-008 amendment (Proposed). Whatever is chosen, the session host needs a fallback to a plain spawn when the antivirus refuses an integrated launch. |
| Q8 | The session engine keeps one VT screen per session and cleans it at each region boundary, instead of creating "a fresh VT state" per region as spec section 5.5 item 1 words it, so that input modes, the kitty keyboard stack, and the pen persist across commands. Observable differences: a restore-cursor across a command boundary and REP as the first sequence of a region (ADR-022). Accept this reading and a spec erratum? | Accepted by the lead as ADR-022; work continues on it. |

## Machine (probe 2026-11-14)

Windows 10 Home 22H2 (19045) · 12 cores · 16 GB RAM · 29 GB free on C: (NTFS) · `SLOTS=1 JOBS=7 WORKERS=8` (raised from 4 at the human's request, 2026-11-14; hard cap 12 concurrent subagents incl. reviewers)
Rust 1.97.1 (pinned) · VS Build Tools 2022/2026 + SDK 10.0.22621 · Git Bash · pwsh 7.5.13 (dotnet tool)
Shells present: pwsh 7, Windows PowerShell 5.1, cmd, Git Bash, ssh.exe. Missing: nvim, less, fzf, btop, zsh, fish.
Installed by the lead (user-level): PowerShell 7 (dotnet global tool), cargo-nextest, cargo-deny, rust-std for linux-gnu and aarch64-apple-darwin.

## Work packages — M0

Status: `todo` → `running` → `review` → `merged` (or `blocked`). One row per WP.

| WP | Agent | Title | Status | Branch | Reviewer verdict |
|---|---|---|---|---|---|
| M0-L1 | lead | Workspace bootstrap, toolchain, lint/deny config | merged | main | gate below |
| M0-L2 | lead | `console-domain` v0.1 (IDs, ExecEnv/EnvPath, LaunchSpec, session FSM) | merged | main | gate below |
| M0-L3 | lead | `console-protocol` v0.1 (schema, framing, negotiation, handshake) | merged | main | gate below |
| M0-L4 | lead | GPUI pin (ADR-016) | merged | main | resolve only; build in M0-07 |
| M0-01 | crate-implementer | `console-platform::ipc` — named pipe / Unix socket endpoint | **merged** (166f73d) | removed | APPROVE_WITH_FOLLOWUPS, 6 fixed in round 1; gate + both cross checks passed on main |
| M0-02 | crate-implementer | `console-platform` dirs, single instance, detached spawn | **merged** | removed | APPROVE_WITH_FOLLOWUPS → 7 fixed in round 1; combined gate passed on main |
| M0-03 | crate-implementer | VT-library comparison spike → ADR-011 | **merged** | removed | CHANGES_REQUIRED → fixed in round 1; gate (103 tests) + both cross checks passed on main; ADR-011 accepted |
| M0-04 | crate-implementer | ConPTY evaluation spike → ADR-015 | **merged** (1aae1e7) | removed | APPROVE_WITH_FOLLOWUPS; gate + both cross checks passed on main; ADR-015 accepted |
| M0-05 | crate-implementer | `console-store` skeleton + `console-platform::fs` | **merged** | removed | CHANGES_REQUIRED → fixed in round 1; combined gate passed on main |
| M0-06 | crate-implementer | `consoled` skeleton + `console-client` + toy resource | **merged** (4cf4c1d, follow-ups 30c69b5) | pending removal | round 1 CHANGES_REQUIRED -> fixed; round 2 APPROVE_WITH_FOLLOWUPS; gate (125 tests) + both cross checks + hygiene passed on main; 0 daemons left; follow-up round merged (143 tests; control handler wired; forced exit code 5): gate pending |
| M0-07 | ui-implementer | GPUI window skeleton, headless tests, AccessKit check | **merged** (adb3ff7) | removed | APPROVE_WITH_FOLLOWUPS; gate passed on main |
| M0-08 | test-hardener | Benchmark harness + protobuf delta benchmark | **merged** (a84e29b) | removed | APPROVE_WITH_FOLLOWUPS; gate (90 tests) + both cross checks passed on main |
| M0-09 | crate-implementer | `cargo xtask` hygiene/ci/bootstrap + CI workflow | **merged** | removed | CHANGES_REQUIRED → fixed in round 1; combined gate + hygiene passed on main |
| M0-10 | ui-implementer | GUI ↔ daemon: toy resource view, reconnect | running | worktree | |
| M0-11 | test-hardener | Daemon integration harness: GUI-kill survival, job breakaway, reconnect | running | worktree | |
| M0-13 | crate-implementer | `console-platform::{control, process}`: OS stop requests (console control events, signals), process queries by PID | **merged** (4b11a95) | removed | round 1 CHANGES_REQUIRED → fixed; round 2 APPROVE_WITH_FOLLOWUPS (full suite ran: 330 passed) → 7 follow-ups fixed (331 tests; unix kill fails closed); gate (331 tests) + both cross checks + hygiene passed on main, dependents compile; unix code has never run |
| M1-01 | crate-implementer | `console-blocks`: segmentation state machine + block document (started early; needs only C-0.3) | **merged** (108b340) | removed | round 1 CHANGES_REQUIRED → fixed; round 2 APPROVE_WITH_FOLLOWUPS; gate (90 tests) + both cross checks passed on main |
| M1-02 | crate-implementer | `console-input`: key/paste/mouse/focus encoder (started early; no dependencies) | **merged** (5b998ea) | removed | APPROVE_WITH_FOLLOWUPS; gate (101 tests) + both cross checks passed on main |
| M1-03 | crate-implementer | `console-render`: height index, viewport virtualization, follow mode (started early) | **merged** | removed | CHANGES_REQUIRED → fixed in round 1; gate (50 tests) + both cross checks passed on main |
| M1-04 | crate-implementer | `console-platform::procenv`: session environment capture (started early) | **merged** | removed | CHANGES_REQUIRED → fixed in round 1; gate (126 tests) + both cross checks passed on main |
| M1-05 | ui-implementer | `console-ui::terminal`: terminal grid element (cell-grid text, colours, cursor), frame-time measurement (started early; needs M0-07) | **merged** | removed | APPROVE_WITH_FOLLOWUPS → fixed in round 1; combined gate passed on main |
| M1-06 | crate-implementer | `console-shell`: integration scripts, injection, OSC 7711 parser, live shell tests through pinned ConPTY | fix round 2 (last) | worktree-agent-a44e1349fd1770283 | round 2 CHANGES_REQUIRED (small): a user's `PROMPT_COMMAND` sees a clobbered `PIPESTATUS`; PowerShell gap accepted as documented and pinned (Q7); no Defender detection in the review run; squash-merge planned |
| M1-07 | crate-implementer | `console-pty`: cross-platform `Pty` adapter (POSIX impl, contract tests, M0-04 follow-ups) | **merged** (efb68ca, round 2 f77d11c) | removed | APPROVE_WITH_FOLLOWUPS → 7 fixed in round 1; round 2: intermittent in-box test explained (in-box host paints between split writes), real waits, process-table rule; gate (150 tests, pinned ConPTY required) + both cross checks + hygiene passed on main |
| M0-12 | test-hardener | Benchmarks: named-pipe round trip, frame-size sweep, gate-safe baselines | **merged** (b920016) | removed | APPROVE_WITH_FOLLOWUPS → 5 fixed in round 1; combined gate with C-1.2 (305 tests) + both cross checks + hygiene passed on main |
| M1-08 | crate-implementer | `console-platform::profiles`: shell and profile detection | **merged** (a6b29db) | removed | APPROVE_WITH_FOLLOWUPS → 4 fixed in round 1; gate (292 tests) + both cross checks + hygiene passed on main |
| M1-09 | crate-implementer | `console-wsl` part 1: path translation, host channel protocol, install plan | **merged** (f2ffa8c) | removed | round 1 CHANGES_REQUIRED → fixed; round 2 APPROVE_WITH_FOLLOWUPS; gate (101 tests) + both cross checks passed on main |
| M1-10 | crate-implementer | `console-render::document`: client-side document model (deltas, row cache, fetch and window requests) | **merged** (60a4448); follow-up round on the branch | worktree-agent-ae47218bb23443dc7 | round 1 CHANGES_REQUIRED → fixed; round 2 APPROVE_WITH_FOLLOWUPS (139 tests); gate + both cross checks + hygiene passed on main, GUI crates still compile; follow-ups 1–2 (time-based fetch retry with a wake-up, chrome in height estimates) must land before a UI uses the view |
| M1-11 | ui-implementer | `console-ui::blocks`: command header, status, trust badge, collapse, error block | **merged** (2cbdba6) | removed | round 1 CHANGES_REQUIRED → 9 fixed; round 2 APPROVE_WITH_FOLLOWUPS; gate (243 tests) + hygiene passed on main |
| M1-12 | crate-implementer | `console-blocks::history`: compact block history with per-client reflow | **merged** (b036875) | removed | APPROVE_WITH_FOLLOWUPS → `seal` implemented in round 1; gate (146 tests) + both cross checks + hygiene passed on main |
| M1-13 | crate-implementer | `console-blocks::engine`: session engine (scanner + segmentation + VT screens + history → document changes) | fix round 1 | worktree-agent-a1e7cadbd960469ca | CHANGES_REQUIRED (by reading): rows lost when the alt screen is left after a shrinking resize; change hints can start one row too late with the real history. Watcher compared with the VT parser state by state: no disagreement. ADR-022 written |
| M1-14 | ui-implementer | `console-ui::input`: GPUI keys, text, IME, paste, mouse, focus → `console-input` encoding | **merged** (1528c3b); follow-up round on the branch | worktree-agent-a16e6efde238aa41b | round 1 CHANGES_REQUIRED → fixed; round 2 APPROVE_WITH_FOLLOWUPS (344 tests); gate (344 tests) + hygiene passed on main |

## Contract log

| Version | Date | Change |
|---|---|---|
| C-0.1 | 2026-11-14 | `console-domain` 0.1: `ids`, `env`, `session`. `console-protocol` 0.1: `console.v1` schema (handshake, errors, daemon control, toy resource), `FrameCodec`, `negotiate`, `handshake::*`, `Channel`. Protocol version 1.0. |
| C-0.2 | 2026-11-14 | Additive: `console-domain::layout` (`LayoutNode`, `Pane`, `Edge`, `Axis`, `Rect`, split/remove/move/swap/set_weights/rects, canonical form) and `model` (`Workspace`, `View` with revision-checked `edit_layout`/`close_pane`, `Surface`, `placements`, `close_view_impact`). No change to C-0.1 items. |
| C-0.3 | 2026-11-14 | Additive: `console-domain::block` (`BlockKind` with stable ids, `BlockEnvelope`, `ContentOrigin`, `Trust`, `BlockLifecycle`, `CommandMeta`, `CommandStatus`, `ExitInfo`, `Timestamp`). New skeleton crates `console-blocks`, `console-input`, `console-client`. |
| C-1.0 | 2026-11-14 | Additive: `proto/console/v1/session.proto` (LaunchSpec, sessions, TerminalModes, SessionEvent, documents: BlockInfo, Row/StyleRun, ViewportWindow, DocumentDelta, BlockRows, AltScreenDelta) wired into `ClientFrame`/`ServerFrame` (200–224); `console_protocol::convert`; capability `sessions.v0` (unstable until M2 exit). ADR-008 fixes OSC 7711 and the two-channel model. |
| C-1.1 | 2026-11-14 | Additive: `console_protocol::STREAM_FRAME_TARGET_LEN` (64 KiB); `console_blocks::rows::{RowStore, SimpleRowStore}` (seam between the session engine and block history; rows are `console_terminal::Row`); workspace table gains the VT, unicode, `libc`, `base64`, `getrandom`, `subtle` crates; `criterion` pinned to 0.7. |
| C-1.2 | 2026-11-14 | Additive. `session.proto`: `BlockInfo.cursor`, `RowsDelta.base_revision`, `DocumentSubscribeRequest.force_snapshot`, `DocumentSubscribeResponse.{alt_screen, page, total_blocks}`; documented rules: paged snapshots are installed only complete and in order; a `BlockRowsResponse` is ordered after every delta that brought the block to its `revision` and before any later change; every revision change reaches every subscriber. `console_blocks::rows::RowStore::seal()` (default no-op). Origin: M1-10 and M1-13 requests, confirmed by review. |

## Gate results

| Date | Scope | fmt | clippy | nextest | deny | linux check | macOS check |
|---|---|---|---|---|---|---|---|
| 2026-11-14 | console-domain, console-protocol (C-0.1) | pass | pass | 56 passed, 0 failed | pass | pass | pass |
| 2026-11-14 | default members after bootstrap (`ci-gate.ps1`) | pass | pass | 56 passed | pass (unmaintained scoped to workspace deps) | n/a | n/a |
| 2026-11-14 | console-domain (C-0.2) | pass | pass | 51 passed, 0 failed | n/a | pass | pass |
| 2026-11-14 | console-ui, console, domain, protocol after merging M0-07 | pass | pass | pass (console-ui + console: 20; domain; protocol) | pass (licenses, advisories, bans, sources) | n/a (GPUI) | n/a (GPUI) |
| 2026-11-14 | console-platform, protocol (C-1.0), domain after merging M0-01, **with per-checkout artifact isolation** | pass | pass | 141 passed, 0 failed | pass | pass | pass |
| 2026-11-14 | console-pty, xtask after M0-04; console-input after M1-02; console-benchmarks after M0-08; console-platform after M1-04 | pass | pass | 78 / 101 / 90 / 126 passed | pass | pass | pass |
| 2026-11-14 | combined: console-platform, console-store, xtask, console-ui, console after M0-05, M0-09, M1-05, M0-02 | pass | pass | 535 passed, 0 failed | pass | pass (platform, xtask) | pass (platform, xtask) |
| 2026-11-14 | `cargo xtask hygiene` on main | — | — | 253 tracked files, 0 violations, 9 warnings (GPUI-glue cfg in console-ui) | — | — | — |

## Decisions (ADRs)

010 IPC protocol · 019 unix runtime directory · 012 platform tiers + verification policy (**Q1**) · 016 GPUI pin · 017 toolchain/tooling · 018 direct PTY bindings.
015 pinned ConPTY 1.25.261109001 (accepted) · 008 shell integration (OSC 7711) · 020 instance-lock name · 021 segmentation rules.
011 VT library: `alacritty_terminal` 0.26.0 for M1–M3, re-decide before M4 (accepted).
Pending from spikes: 009 daemon replacement (M2, Spike D) · 013 WSL host (M1, Spike E) · 014 installer (M5).

## Deviations from the kickoff prompt (spec wins)

- Platforms: spec v1.2 = three tier-1 platforms, not "Windows primary, POSIX compiles" (ADR-012).
- Spec was at the repo root; moved to `docs/spec/`. Agent definition referenced v1.1; fixed to v1.2.
- `cargo xtask` is the contributor entry point (spec §11.4); `scripts/*.ps1` stay as local orchestration (ADR-017).
- Extra crates in the workspace: `console-platform`, `console-wsl`, `console-wsl-host`, `xtask` (spec §12), and `console-client` (ADR-017).
- Probe default for `jobs` made RAM-aware (16 GB → 7).

## Metrics and measurements

| What | Value | Conditions |
|---|---|---|
| Zed git dependency in `~/.cargo/git` | 1.2 GB (db 495 MB + checkout 637 MB) | rev e8bc16ac, 2026-11-14 |
| Lockfile size | 597 packages | with GPUI |
| Slot target after tool install + contract crates | debug 0.30 GB, release 1.44 GB | `cargo install` of nextest + deny |

## Follow-ups

- F-1: `LICENSE-MIT` / `LICENSE-APACHE` files and NOTICE (ConPTY MIT notice ships with Console, spec §12.2).
- F-2: done (C-0.2). Remaining domain work for M3: undo/redo stack, focus-neighbour navigation, minimum pane size, layout presets.
- F-3: Release-build reproducibility check (M0 exit) — lead only, `CONSOLE_ALLOW_RELEASE=1`, one at a time.
- F-4: Unit tests cannot cover "peer with a different user SID is rejected" without a second account; documented gap unless a second local account is provided.
- F-5 (from M0-07 review, for WP M0-10): assert visible text in `console-ui` tests (today only a constant is checked); put `uia_probe.ps1` into a gate so an accidental accessibility opt-out in `run()` is caught; replace the substring manifest check with the `cargo xtask hygiene` graph rule; assert the title on the opened window.
- F-6: Rust 1.97.1 builds the pinned GPUI (M0-07): no toolchain change. AccessKit: Windows verified at runtime; macOS and Linux present in source, unverified (pending CI). GPUI build cost: first `check -p console-ui` 1 m 30 s (+0.5 GB), test build 2 m 07 s (+0.76 GB, ~3 GB build RAM), `console.exe` 13.9 MB, idle app 51 MB. Always gate UI crates with exactly `-p console-ui -p console`.
- F-7: `apps/console` is a console-subsystem binary for now (a conhost child appears); the GUI-subsystem switch and CLI attach behaviour (spec §6.1) are scheduled with the CLI work.
- F-8 (M0-01 review, for the M5 security review / F-046): unverified whether an unelevated daemon can read an elevated client's token for the peer check; macOS full-backlog `ECONNREFUSED` behaviour; the PID-based peer check is weaker than a token-based one (the DACL is the real barrier).

## Incident 2026-11-14: shared target directory mixed artifacts between worktrees (fixed)

Cargo names artifacts of workspace members from their workspace-relative path, so all worktrees
mapped e.g. `console-domain` to the same files in the shared slot target, and cargo's mtime
freshness check reused another worktree's build. Found when `main` failed with "no `Trust` in
`console_domain`". Any gate run before commit "per-checkout artifact isolation" may have compiled
against another worktree's version of a workspace crate.
Fix: `scripts/cargo-slot.ps1` gives each checkout its own `codegen-units` value for workspace
members (part of the artifact hash; ids in `%LOCALAPPDATA%\console-dev\checkout-ids.json`), and
the root manifest pins third-party packages to 16 so dependencies stay shared. Verified: main and
a worktree build separate `console-domain` artifacts and each stays fresh after the other builds.
Consequences: every running worker was told to merge `main` and re-run its gates; every merge is
gated again on `main` (authoritative); results of M0-07 and M0-01 were re-gated on `main` after the fix
(both re-gated on `main` after the fix: M0-01 row above; M0-07 see F-9).
- F-9: done. `-p console-ui -p console` re-gated on `main` with isolation active: pass.
- F-10 (M0-04 review → WP M1-07): daemon must be console-less or install a control handler (spawn clears "ignore Ctrl-C" process-wide); require-pinned switch for tests; OS-build guard on in-box expectations; `.bat`/`.cmd` quoting; non-blocking drop.
- F-11 (M0-02 report): `Local\console-<channel>` mutex has no user SID (two users in one logon session collide; channel `dev-slot-N` collides with the build wrapper's mutex) → add the SID hash; `Dirs.runtime` and the ipc socket directory differ → align both on ADR-019.
- F-12 (M0-02 report): every executable that calls `spawn_detached` must begin `main` with `console_platform::spawn::broker_helper_main()`; cargo/rustup put child processes in a kill-on-close job without breakaway, so dev runs take the WMI broker path.
- F-13 (M1-02 report): the scratchpad directory is shared between workers; workers must use unique file names there.
- F-14 (M1-02 review): under kitty flag 8 without flag 16, AltGr+Q emits `CSI 113 u` and the produced `@` is lost; decide (ADR) whether to send associated text or plain text there. Add a proptest strategy that nests paste end-markers deterministically.
- F-15 (M0-05 report, **for the human**): the agent session's processes run **elevated** (High integrity). Files created without an explicit owner belong to Administrators, and permission/peer-check tests run as an elevated user. Spec §11.2: Console never runs elevated. Re-run the permission-sensitive suites from a non-elevated shell before M0 exit.
- F-16 (M0-09 report): `integration-tests/` and `apps/consoled` are not in the OS-`cfg` allow-list; `xtask/tests/` must not exist (Windows cannot relink a running xtask.exe); content rules read the working tree.
- F-17 (M1-05 report): the UI derives cluster widths with `unicode-width`; the daemon's VT library may disagree (emoji with variation selectors, ambiguous width). Decide with ADR-011: either one shared width rule or per-cluster widths on the wire `Row`.
- F-18 (M1-05 report): the pinned GPUI wakes every vsync, idle CPU measured 0.6–1.9 % of a core against M-07's < 1 %; investigate in the M1 rendering work. Frame-time numbers so far are dev-profile on a busy machine: indicative only.
- F-19 (M0-08 report): protobuf meets M-03 (24-row delta encode+decode p95 28–41 µs, 3–4 % of 1 ms, pipe I/O excluded; shared machine). `STREAM_FRAME_TARGET_LEN` = 64 KiB added to the protocol; baselines must be re-taken on quiet hardware; a p95 gate needs the median of three runs. Hook false positive: the guard splits on `;` inside quoted arguments and matches command names inside quoted text.
- F-20 (M1-01 report): decide the Scenario M rule for `clear` typed as a command (ED 2/3 between `C` and `D`); accept `CommandLine { text, truncated }` and per-field trust (`Labeled<T>`).
- F-21: the machine is used interactively by the human (a full-screen game ran during UI measurements; the M1-05 demo took focus). Binding do-not-disturb rule added to `wp/COMMON.md`.
- F-22 (M0-03 report, pending review): both VT backends run behind `VtScreen` (conformance: alacritty 44/47, ghostty 45/47). ADR-011 (Proposed) recommends `alacritty_terminal` for M1–M3 and a re-decision before M4: libghostty-vt is the better emulator (grapheme clustering, far lower resident memory) but needs Zig and network downloads at build time, a binding published the same day, a `!Send` handle, and has no API for scrolled-off rows. Six `alacritty_terminal`/`vte` defects are worked around in the adapter. Zig 0.17.1 (399 MB + 96 MB zip) remains in `%LOCALAPPDATA%\console-tools\`.
- F-23 (M1-03 report, pending review): `HeightIndex` is an arena B+-tree sum tree (fan-out 32). Bench profile, shared machine: 10,000 blocks / 1M lines — `block_at` 76 ns, `visible` 384 ns, whole frame about 1 µs (0.007 % of the 16.7 ms M-04 budget); 1,000,000 blocks — whole frame 5–9 µs, about 130 bytes per block. Answer to spec §20 question 3: "sum tree vs B-tree" is not a real choice; fan-out 16–64 is equivalent, a flat prefix-sum vector is 90–420× slower at 1M blocks. Workspace `criterion` pinned to 0.7 (0.8 needs a C compiler through `alloca`).
- F-24 (M0-08 review): the stored Windows baselines are too noisy to gate on (an unchanged build failed `bench-compare`: decode.toy p50 +58 %, bimodal; calibrated batch differs between runs). Do not wire `bench-compare` into CI until: batch pinned per metric, baselines re-taken on a quiet machine, `--save-baseline` requires a clean tree, a metric without a baseline is not a silent pass, `MachineInfo` child processes use CREATE_NO_WINDOW. Measure 64 KiB and 256 KiB frames to confirm `STREAM_FRAME_TARGET_LEN`. The §20 Q5 answer is recorded as **indicative**: codec cost for a 24-row delta is 3–4 % of the M-03 budget (reviewer's independent run: p95 34 µs); M-03 itself (the daemon hop with pipe I/O) is not measured yet.
- F-25: `console_ui::run` activates its window on start, so `console.exe` and `uia_probe.ps1` take focus. Make activation an `AppOptions` field (default on for the product, off for probes and tests) in WP M0-10.
- F-26 (M0-02 round 1): `create_all` refuses only a non-private runtime directory; config, data and log directories with wider permissions are tightened, not refused (accepted). Residual broker case: a daemon can run unreported only if the launcher dies while waiting; the instance lock bounds it. WMI timeout paths are untested. All Windows evidence comes from a High-integrity session (Q5).

## Interruption 2026-11-14: Fable usage limit (resets 2026-11-21 16:00 Europe/Stockholm)

All nine running subagents stopped at once with HTTP 429 "You've hit your Fable limit". No
process was left running; every worktree keeps its work (some uncommitted). To continue, resume
each agent with SendMessage (same agent id keeps its context) once requests are accepted again;
do not start fresh agents for these packages.

| WP | State when interrupted | Worktree branch | Uncommitted files |
|---|---|---|---|
| M0-06 daemon + client | early (reading sources) | worktree-agent-a75c86ab2f6fbbed2 | 2 |
| M0-03 VT spike | fix round 1, code done, writing docs | worktree-agent-a8a0574be30aaa3b7 | 3 |
| M1-01 segmentation | fix round 1, fix committed (76cf24e), gates/report pending | worktree-agent-aa9102a52737da723 | 0 |
| M1-06 shell integration | mid-implementation (PowerShell exit-code rule) | worktree-agent-a44e1349fd1770283 | 11 |
| M1-07 PTY adapter | adapter committed (f8fc07b), gates/report pending | worktree-agent-a7205a4abb96c5ab9 | 0 |
| M0-12 IPC benchmarks | early (IPC harness module) | worktree-agent-acd5f89b5c0b44cb0 | 9 |
| M1-08 profile detection | mid-implementation | worktree-agent-a60a8045a8e247435 | 5 |
| M1-09 WSL paths + channel | mid-implementation | worktree-agent-a1506c5d707eec96d | 5 |
| M1-10 document model | just started | worktree-agent-ae47218bb23443dc7 | 0 |

Resumed 2026-11-14: the human reset the Fable limit; all nine interrupted agents were resumed with SendMessage (context kept).
- F-27 (ADR-011 / M0-03): `VtScreen::feed` returns the bytes consumed and must be looped with `take_scrolled_rows`/`take_replies`; every `Chunk::Marker` is preceded by `Chunk::Vt([0x18])` for the screen active before the marker; never require `VtScreen: Send`. Workspace now shares `unicode-width` 0.2 and `unicode-segmentation` between `console-terminal` and `console-ui` (F-17 partly closed: clustering rules still need one shared function). Upstream defects to report: six in `alacritty_terminal`/`vte`. Zig 0.17.1 (about 500 MB) remains in `%LOCALAPPDATA%\console-tools\`.
- F-28 (M1-01 round 2, for the session-controller WP): fix "clear, then a nested shell that draws, still scrolls at the outer command's end"; property-test `Document::evict` and make it better than O(n) per call; Scenario M through a real ConPTY; the shadow property compares Command blocks only.
- F-29 (M1-07 review): Windows sessions start in the OEM code page; switching to 65001 is owned by the shell bootstrap (WP M1-06). The daemon must keep a `Pty` until its reader has returned `Ok(0)`.
- F-30 (M1-08 report): detection reads the process `PATH`, not the rebuilt login environment; MSYS2 outside `msys64`, Scoop installs are not found. This machine: PowerShell (default), Windows PowerShell, Command Prompt, Git Bash, Ubuntu (WSL), docker-desktop (hidden).
- F-31 (M0-12 report, pending review; **indicative**, shared machine, one process, no PTY/VT/rendering): named-pipe ping p95 18–27 µs (about 2–3 % of the 1 ms M-03 budget); keypress echo p95 28–32 µs; connect + handshake p95 0.1–0.3 ms (under 0.1 % of the 300 ms M-05 budget); 64 KiB stream about 240–270 MB/s, bound by client-side protobuf decode, not the pipe. The 64 KiB stream-frame target is kept: one frame occupies the connection for about 40 % of the M-03 budget at p95; 256 KiB would exceed it. `bench-compare` still fails unchanged code on this busy machine (12 of 34 metrics over 10 %): keep it out of CI until quiet baselines exist.
- F-32 (M1-07 round 1): `console_pty` quotes `cmd.exe` arguments as data: only switches before `/c` or `/k`, then command and arguments one element each; a ready-made command line in one argument no longer works (compound start-up commands go in a script or the environment). `KILL_EXIT_CODE` is `0xE04B494C` (the M0-04 spike report still says 1; historical). Windows `Signaled` only for adapter actions; a typed Ctrl-C is `Code(0xC000013A)`. POSIX children get close-on-exec descriptors (not run here). A run without the pinned ConPTY pair fails a sentinel test.
- F-33 (M1-09 round 1): `WslTarget { system_dir, distro, user }` — the caller passes the system directory, so `console-platform` needs a `system_directory()`; `console-wsl-host` must depend on `console-wsl` for the codec. Verification and start are one gated command (`exec /proc/self/fd/3` after the daemon's go line); untested against a live distribution (Q2).
- F-34 (M0-06 report): `console-client` facts for GUI and CLI — call `events()` before `toy_subscribe`; handle replay and snapshot; a receiver 4,096 events behind is closed without `Disconnected`; `spawned().method == InsideJob` means the daemon dies with the launcher's job. Daemon exit codes: 0 stopped, 1 failed, 2 usage, 3 lock held, 4 endpoint held. Only Ctrl-C is graceful until WP M0-13 is wired in.
- F-35 (M1-09 round 2, for the `console-wsl-host` WP): `HostGate` extends its header buffer before the bound check (one chunk over the stated constant memory) and is `Clone` (two tokens per stream): fix both. A missing `/proc` exits 95 and is misread as `ChecksumMismatch` after a pointless reinstall; `noexec` gives shell 126 → `LaunchFailed`: add distinct exit codes and fallback reasons. Harden the scripts (fixed `PATH` first; check ownership and mode of descriptor 3). The host must close inherited descriptor 3; the caller needs a timeout and a kill on gate error. `RESTART` skips the probe, so only the script guard refuses root there. The two Linux-only tests (descriptor binding after a swap) have never run; dash/busybox behaviour is unverified (Q2, pending CI). Widen the proptest alphabet beyond `\PC`.
- F-36 (M1-06 report, pending review): `plan_injection(&InjectionRequest) -> InjectionPlan { program, args, env, files, level }`; `parse_verified(&[u8], &Nonce) -> Result<VerifiedMarker, MarkerError>`. The terminal must answer `CSI 6n` at once (about 510 ms each otherwise, and input can be lost). Residuals to decide after review: bash and fish `set` shows the nonce variable; programs started by the PowerShell profile inherit `CONSOLE_NONCE`; fish's own OSC 7 cannot be turned off. Requests: hygiene allow-list for `crates/console-shell/tests/`; spec §5.4 table says the PowerShell bootstrap dot-sources `$PROFILE`, but PowerShell loads it itself.
- **Incident (2026-11-14, no harm done):** a read-only process-table walk in the M1-06 test harness followed a reused PID and counted a program of the machine's user as part of a test session. Nothing was done to that process. COMMON.md now forbids acting on any process a test did not start; the M1-06 reviewer and the M1-07 worker are auditing every helper that discovers processes.
- F-37 (disk, 2026-11-14): free space swings between 13 and 23 GB within an hour. Measured: build slot 9.7 GB, cargo registry 1.6 GB, cargo git 1.1 GB, worktrees under 0.1 GB. The swing is the repo-local `target/` (3.6 GB and growing) that VS Code's rust-analyzer builds outside the slot (Q4): `disk-gc.ps1` deleted it and rust-analyzer rebuilt the whole workspace, GPUI included, each time. `disk-gc.ps1` now leaves it alone while rust-analyzer runs. Orphaned per-checkout artifacts of removed worktrees stay in the slot until `disk-gc.ps1 -WipeSlots` (one full rebuild); do that at the M0 gate, when few workers are building.
- F-38 (C-1.2): the benchmark delta builder leaves `RowsDelta.base_revision` unset so payloads match the stored baselines; set it when baselines are next taken on a quiet machine. The daemon-side document publisher (console-mux) must honour the C-1.2 ordering rules; M1-10's client relies on them.
- F-39 (M1-12 review, for console-mux): cap row fetches by bytes as well as rows (a row can hold `cols` × 4,096 bytes); debounce width changes (a new width rebuilds an index in O(closed lines), 17 ms at 1,000,000 lines here; only 4 widths are cached); 32 MiB holds about 398,000 plain 80-cell lines, so M-08 needs M2 eviction and a partial-eviction API on the store.
- F-40 (M1-13 report, pending gates): requests to `console-terminal` — `VtScreen` should report alt-screen switches, ED 2/3, RIS, title changes, and bell at their byte position and offer a "clean primary grid" call; today the engine runs a second parser. Schedule after M1-13 merges.
- **Incident (2026-11-14 20:04-21:32, resolved):** the M1-07 worker's reproduction scripts started 18 busy-loop processes as synthetic load (`Start-Process pwsh`); its cleanup stopped only the `pwsh` launcher shim, so the `dotnet pwsh.dll` children ran on at about 11 of 12 cores for up to 90 minutes, on a machine a person is using, and caused timeouts in the M1-06 reviewer's live run. Origin confirmed from the worker's scripts in the scratchpad; the lead stopped exactly those 18 (matched by full command line and creation time); CPU load fell from 100 % to 17 %. COMMON.md now forbids synthetic load and requires that every started process can be stopped and is verified gone. Cause on the lead's side: the round-2 instruction asked for iterations "while another build or test run is active", which invited it.
- F-41 (M1-06 review): the session controller must keep OSC 7711 payloads (they carry the nonce in clear; no replay protection) out of everything stored, logged, exported, or shown to agents; ADR-008 needs amendments for seven of the worker's deviations and a decision on unix nonce transport (inherited descriptor or one-shot file) before unix or WSL2 sessions. Open-channel `9;9;<path>` and cmd `$P` carry raw UTF-8 whose continuation bytes can equal 0x9C: `MarkerScanner` must not treat 0x9C inside a UTF-8 sequence as ST (check `console-terminal`).
- F-42 (M0-13 review, pending round 1): wire `ControlHandler` into `consoled` through the M0-06 branch's `bridge()` / `StopSink::request_stop_and_wait(CLOSE_GRACE)`; keep the handler in `main` until shutdown has finished; a second Interrupt during shutdown forces exit. Unix signal handling has never run (CI list in the report).
- F-43 (M1-11 round 2, for the block-list WP): `command_header_from` with cached `HeaderContent` freezes a running block's duration (content bakes in the clock) — rebuild content for running blocks each tick, cache only closed blocks; `HeaderContent`/`ErrorContent`/`DisplayCommand` have public fields, so the byte bounds hold only for content built by `header_content`/`error_content` (make fields private or never construct them by hand); accessible-label quotes are not escaped (a cwd can insert a fake `command: "…"` segment; status, exit, trust cannot be imitated) — escape quotes; a clipped running header still wakes its view at 1 Hz, so the list must virtualise; `Rerun` inserts the original text without submitting; element functions returning `impl IntoElement` from functions that take references need `+ use<…>` in edition 2024. Not re-run: the real-window UI Automation check after the label order changed.
- F-44 (M1-14 report, pending review): GPUI at the pinned revision does not report modifier side, scan code, virtual key, key location, AltGr state, or a dead-key flag; Pause/ScrollLock/PrintScreen/NumLock are silent on Windows; IME is IMM32, not TSF. Spec §7.4 items not met as a result: TSF, per-side Option-as-Meta, exact win32-input-mode, application keypad on Windows and macOS, PRIMARY paste. Needs an ADR (accept, upstream, or patch GPUI) before M1 exit. Requests to `console-input`: plain text for AltGr under kitty flag 8 without 16 (F-14), `encode_text` for committed text, borrowed `KeyEvent::text`, alternate scroll plus an alt-screen mode flag. A hardware checklist for the human is in `docs/progress/spikes/M1-14-input.md` §7.
- **Incident (2026-11-14 21:49, no harm; needs the human's decision, Q7):** the M1-06 fix round's PowerShell launch (`-NoProfile` plus an inline bootstrap that loads the profile files) was refused by Microsoft Defender as `Trojan:Win32/ClickFix.ZZI!MTB`. Two detections with ten command lines are in the machine's protection history; they come from that test run and need no action. The worker withdrew the change (kept as commit 552e733 for reference) and tried nothing further.
- F-45 (M1-06 round 1): the OSC scanner must end an OSC only at BEL or `ESC \`, never at a raw 0x9C (`E6 9C AC` occurs in OSC 9;9 paths): verify `console_terminal::MarkerScanner`. bash with `HISTCONTROL=ignoreboth` cannot report the text of a repeated command (`X` without text; no correct source exists). The PowerShell bootstrap is `Get-History` entry 1 (not fixed). Measured: an unanswered `CSI 6n` costs about 524 ms per prompt, an answered one about 21 ms. Requests: hygiene allow-list for `crates/console-shell/tests/`; a nextest test group limiting `console-shell::live` concurrency. ADR-008 amendments pending: `H` level argument, `X` without command line, flag `t`, fish `--features no-mark-prompt`, cmd `aid=cmd` and `level=prompt`, where each shell keeps the nonce, unix nonce transport.
- F-46 (M0-06 round 2): `console_platform::ipc::Connection::abort_handle()` (cancel I/O, release the OS handle without waiting for the peer) is needed before terminal sessions: a kicked never-reading client's pipe handle outlives its connection slot on Windows. `Client::events()` returns `EventReceiver`. Wire `ControlHandler` through `control::bridge()` after M0-13 merges.
- F-47 (M1-13 review, follow-ups beyond round 1): `RowsChanged` ranges are in PTY-width rows, so per-client widths need another coordinate in console-mux; an open block's store is unbounded and cannot be evicted (M2); a fuzz target for the engine and the watcher; Scenario M through a real ConPTY is still open (F-28); the CPR after a region boundary is `1;1` and conhost's reaction after a resize is unverified.
- F-48 (M1-06 round 2): `MarkerScanner` already ends an OSC only at ESC-backslash, BEL, CAN, or SUB (no 0x9C handling), but OSC 9 reaches the VT library unless added through `extra_osc`: check the library's 0x9C handling for OSC 9;9 paths. A nonce over the PTY in answer to the hello is unsound (the hello is unauthenticated); `-File` fails under the default `Restricted` policy. The cmd `PROMPT` marker filter is best effort.
