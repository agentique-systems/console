# M0 exit report — Foundations and spikes

Date: 2026-11-18. Spec: `docs/spec/Console_Specification_v2.1.md` §17 (M0), §19.
Started 2026-11-15 (v2.0 restart). Work packages M0-01 … M0-25 (`docs/progress/wp/`).

## Exit criteria (§17)

| Criterion | Result | Evidence |
|---|---|---|
| Every spike has a recorded result and decision | **Met** | Table below; ADR-101 … ADR-111 |
| A fresh Windows machine with the documented prerequisites can clone, build, test, and run a dev instance | **Met on Windows Server 2025** (EC2 base image) | M0-24: all 12 README steps unmodified, ≈40 min; `cargo xtask ci` passed (2,393 tests); dev window "Daemon: connected (version 0.1.0)" (`docs/progress/m0-fresh-machine.md`, screenshot `m0-fresh-machine/dev-window.png`). A Windows 10/11 desktop PC from scratch needs a person; the human's Windows 10 PC built and ran the kernel suite throughout M0 |
| `remote status` shows nothing running | **Met** | 2026-11-18 22:20: 0 instances, 0 volumes, 0 open spot requests after `remote sweep --all` |

## Spikes and decisions

| Spike | Decision | Key evidence |
|---|---|---|
| K — kernel loops and channel | **D-01/D-02, ADR-102**: kernel loops for PowerShell 7 and 5.1 (`PSConsoleHostReadLine`), bash, zsh, pwsh on Linux at Full level; Git Bash at Prompt level; fish pending (M3); OSC 7711 markers with single-use tokens; `rebind` closes channel inheritance on Windows | 66/66 contract tests through the pinned ConPTY (Windows 10), 269/269 on Linux with real prompt frameworks; M-05 p50 0.3–2.6 ms; no Defender detection, no script-block warnings |
| V — emulator library | **D-03, ADR-103**: libghostty-vt 1.0.1 through Console's own binding, built by `cargo xtask vt`; `alacritty_terminal` removed (M0-21) | Conformance 69/70 vs 66/70; EC2 throughput plain 88 MiB/s, TUI 160, SGR-heavy 40; 172 KiB per instance |
| H — session hosts | **D-04, ADR-104**: one `console-host` per kernel session; the daemon never parses terminal output | 20 busy hosts survive a hard daemon kill on Windows and Linux with no lost or repeated line; M-04 share p95 0.23–0.27 ms; idle host 4.6 / 7.7 MiB |
| I — text input on GPUI | **D-10, ADR-110**: keep GPUI (pinned) with a 129-line `gpui_windows` patch in `vendor/`; IMM32 accepted (§8.4 amended by the human) | 22 cases on a real Windows desktop: dead keys/AltGr (de, pl, sv), modifier sides, ja/zh/ko IMEs, UIA Edit, polite live region |
| E part 1 — ConPTY fidelity | **D-11, ADR-111**: pinned ConPTY 1.25.261109001 is required for kernel sessions; no in-box fallback | Every §5.8 case passes pinned; kernel suite pinned 52/52, Windows 10 in-box 0/52 (M0-20) |

Other decisions recorded in M0: ADR-101 (notebook model), ADR-105 (keys encoded in the session
host), ADR-106 (three sync data kinds), ADR-107 (protobuf framing), ADR-108 (storage),
ADR-109 (platform phases); ADR-016 … 020 updated. Contract **C-2.0** declared (domain, client
protocol 2.0, host protocol 1.0).

## M0 deliverables (§17)

Repository and `cargo xtask` (bootstrap, ci, hygiene, conpty, vt, remote, bench); `cargo xtask
ci` runs every gate per platform; `.github/workflows/ci.yml` written (not run: pushing is not
authorised); `cargo deny`; pinned GPUI window (dev instance); pinned ConPTY; local endpoints
with contract tests (`console-platform`); daemon skeleton with autostart, detachment, idle exit
(`consoled`, `console-client`); protocol handshake (C-2.0); store skeleton (SQLite WAL schema v1,
CRC'd chunks, crash-safe publish); benchmark harness (`cargo xtask bench`, reference builders,
baselines, 10 % gate); EC2 build farm (`cargo xtask remote`: images with pinned tools, standard
user runs, desktop sessions, fresh machines, guardrails, three security reviews).

## Gates on main at M0 exit

- Linux arm64 (EC2): `cargo xtask ci` passed at 27b1c3d (2,176+ tests).
- Windows (EC2 builder image): `cargo xtask ci` passed at 6bee5e0 (run 20261118-220658-c7c4),
  after passing twice in M0-25 (2,355 tests).
- Windows (fresh base image): `cargo xtask ci` passed (M0-24).

## Cost

EC2 for all of M0: the budget shows $6.37 (4.2 % of $150; AWS lags about a day); estimated from
instance-minutes ≈ $15–20. Kept between sessions: two images and the bucket, ≈ $2.4/month.

## Carried into M1 (not M0 exit criteria)

**Before the M1 daemon and kernel manager use hosts** (Spike H, M0-08 reviews):
`Closed` after an acknowledged `kernel_exited` is a normal end; byte-bounded client event queue;
op-log limits for input, resize, and pane state; publish a run's pending lines before the delta
that finishes it, every writer before `set_acked_seq`, a queued run before `submit_run`, one
`PasteOrder` per kernel session; §12.4 elevation and `stop_daemon` force are not enforced yet;
C-2.1 candidates "cleared here" and `KernelSession::restore`.

**Kernel:** completion must meet §4.8's 150 ms deadline without blocking the loop (a cold first
completion took ≈40 s on a builder, M0-25); fish `begin…end` wrapping before M3; zsh completion
through zpty; PSReadLine history file.

**UI:** v1 retirements S4, S10–S12 (`console-text`, `console-document-view`, encoders into
`console-terminal`, delete `console-render`, `console-input`, `session.proto`); port Spike I's
live-cell rules, the patched key message, and the system caret; flaky v1 proptest
`viewport::tests::visible_range_matches_a_naive_scan` (input in STATUS); `console daemon status`
(F-044).

**Farm:** per-run scoping of S3 writes (results, cache, exit code); hydrate builder volumes at
boot and drop the test harness's pre-read; bake IDs need a random suffix; re-measure benchmark
spreads on the final images; one-pass parser follow and cheaper row conversion (V); memcheck
replay of Spike V's unexplained Linux seed.

**Not covered in M0:** Narrator/NVDA listening tests (manual, per milestone); dictation and
handwriting; Linux and macOS input methods and GPUI runtime (M3/M4); macOS runs (M4); GitHub CI
run (needs push authorisation).
