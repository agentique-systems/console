# ADR-109: Windows is the reference platform; Linux and macOS join by phase; code is platform-neutral from the start

Status: Recorded 2026-11-18 (D-09, spec §19.1). Validation by CI is **partial**: runtime gates
run on EC2 through `cargo xtask remote`, not yet in a CI service; `cargo xtask ci` on EC2 and the
fresh-machine check are pending (STATUS).
Spec: §13.1 (rules 1–6), §13.2, §13.5, §14.2, §17 (M0–M4), §21 items 4 and 8
Evidence: `docs/progress/STATUS.md` ("Gates on main", Work table, platform order);
`docs/progress/wp/M0-11.report.md`; `docs/progress/spikes/{H,V,K}.md`
Replaces: ADR-012 (equal tier-1 platforms; local verification policy), deleted with this record.
Its minimum-OS table is carried below as provisional (spec §21 item 8).

## Context

ADR-012 (spec v1.2) made Windows, Linux and macOS equal tier-1 platforms from M0 with local
verification only, which could not be evidenced from one Windows PC. Spec v2.0 puts Windows
first and phases the others in. Since 2026-11-16 builds, tests and benchmarks run on EC2
Windows Server and Linux arm64 builders (`docs/infra/remote.md`), which changes what can be
verified before each phase.

## Options

1. **Equal runtime gates on all platforms from the first day** (rejected in §19.1).
2. **Windows-only code** (rejected in §19.1).
3. **Windows is the reference platform; Linux joins the runtime gates no later than the exit of
   M3, macOS no later than the exit of M4; every crate builds for every target in every change;
   platform-specific code is confined to the adapter crates and GPUI (chosen).**

## Decision

The rules of §13.1 stand as written:

1. Windows is the reference platform: primary development host, every feature first, gates on
   every change.
2. Platform phases: Linux by the exit of M3, macOS by the exit of M4; from its phase on a
   platform has the same feature set and gates, and a milestone exits only when its criteria
   pass on every platform in phase.
3. Platform-neutral from the start: `#[cfg(windows)]` and `#[cfg(unix)]` only in
   `console-platform`, `console-pty`, the WSL agent and the GPUI crates (hygiene rule per §14.2,
   enforced in `cargo xtask hygiene`; M0-12). Platforms differ by mechanism, never by a missing
   feature, unless listed in §13.6.
4. Shells are not tied to platforms (any shell on any platform where it exists).
5. Evidence is labelled honestly: until a platform is in phase, its status reads "compiles" or
   "pending", never "verified" (this ADR and every ADR in this series follow it).

**Order of work (lead, `docs/progress/STATUS.md`):** evidence on Windows now; Linux next, then
macOS; no dependency on Windows-only behaviour in neutral code. Linux evidence is gathered early
on EC2 where it is cheap (Spikes K, V, H, the store, `console-platform`), even though Linux's
formal phase is M3.

**Minimum OS versions (provisional, spec §21 item 8):** Windows 10 22H2 (build 19045; the
development machine is exactly this build, and the ConPTY redistributable claims 10.0.17763+);
macOS 13 (spec proposal, not verifiable here); Linux: glibc baseline **not yet set** (§13.2:
"confirmed against GPUI's and ConPTY's requirements in M0": pending, with GPUI on build 19045
unconfirmed until Spike I).

**Verification policy (replaces ADR-012's local policy):** Windows runs build, clippy, tests and
spikes both on EC2 Windows Server (standard user; in-box ConPTY only until the pinned pair is
in the image) and, where a brief says so (Windows 10's in-box ConPTY, Defender on the owner's
configuration, quick compile checks), locally through the build slot. Linux arm64 runs on EC2.
Compile checks (`check --target x86_64-unknown-linux-gnu`, `--target aarch64-apple-darwin`) run
for every crate that does not prevent it. Every merge batch runs clippy and nextest on Linux
(STATUS rule since adca946).

## Consequences

- macOS has no runtime evidence at all; every claim about it in the ADRs of this series reads
  "compiles" or "not run". A C dependency prevents the macOS check of `console-store` from a
  Linux builder (`libsqlite3-sys`: `cc: error: unrecognized command-line option
  '-mmacosx-version-min=11.0'`).
- Linux x86_64 runs nowhere yet (cross-build and compile-check only, Spikes K, V).
- A person's PC stays untouched by load tests; load, extra tools and desktop sessions run on
  disposable EC2 instances (`docs/progress/wp/COMMON.md`).

## Validation

CI is the validator named in §19.1. What exists is EC2-based and run by the lead per merge batch.
Gates recorded in `docs/progress/STATUS.md` (commits and dates from `git log`; debug builds):

| Commit (date) | Where | Result |
|---|---|---|
| ac7d784 (2026-11-15) | Windows 10, local slot | fmt ok; hygiene 0 violations; clippy `-D warnings` ok on six crates; nextest 1148 of 1148 |
| 22ac9fe (2026-11-16) | Linux arm64 EC2, first Linux run ever | nextest default members 2,444 of 2,511; 67 failed, all in v1 code being rewritten, `console-platform` (9, group-writable test roots, fixed in M0-11) and retired crates; domain, protocol, store, terminal, xtask clean |
| 18fab42 (2026-11-16) | Linux arm64 EC2 | 2,140 of 2,143; failing only retiring `console-shell` (2) and deferred `console-wsl` (1) |
| 65371cd (2026-11-17) | Linux arm64 EC2 | 2,074 of 2,075; only deferred `console-wsl` |
| 466697e (after Spike V, date as in STATUS) | Linux arm64 and Windows EC2 | clippy clean; `console-terminal` 230 of 230 each |
| adca946 (2026-11-18) | Linux arm64 EC2 | clippy `--all-targets -D warnings` clean on all default members |
| Spike H runs (2026-11-17) | Linux arm64 EC2; Windows EC2 | Linux 825 of 825; Windows 859 of 862 (2 known `procenv_windows` failures from batch logons; 1 flaky `consoled` idle test) |

The `console-platform` Linux failures were caused by group-writable test roots on the builder
(umask 002), not by `/tmp`; tests use `0700` roots, no check was weakened, and a real second-user
peer test (root run) was added: Linux 444 of 444 (M0-11, merged fec5b56). On Windows EC2, two
`procenv` tests fail under batch logons (no `USERPROFILE` in `HKCU\\Volatile Environment`): a
pre-existing follow-up.

Not run: macOS at runtime; Linux x86_64 runtime; Windows 11; Windows on ARM64; WSL2; a clean
fresh-machine check (M0 exit); `cargo xtask ci` on EC2; Windows lifecycle scenarios of the daemon
(runner mode outside cargo's job; the lead accepted the gap in M0-09).
