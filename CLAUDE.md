# Console: project rules for Claude Code

Console is a Rust + GPUI terminal-born development environment. **The spec is the source of truth:** `docs/spec/Console_Specification_v1.1.md`. Cite it by § and by F-/M-/Scenario IDs. Decisions made during implementation live in `docs/decisions/ADR-*.md`. Progress lives in `docs/progress/STATUS.md`.

## Resource rules (MANDATORY: limited disk and RAM)

- **Never run `cargo` directly for build, check, test, clippy, run, bench, doc, nextest, fuzz, or install.** Always use `scripts/cargo-slot <cargo args>`, e.g. `scripts/cargo-slot check -p console-blocks`. A hook blocks raw cargo. `cargo fmt`, `cargo metadata`, `cargo tree`, `cargo add`, and `cargo --version` are allowed directly.
- `cargo-slot` waits for a free build slot, uses a shared per-slot target dir, and limits jobs and test threads. Waiting for a slot is normal. Don't try to work around it.
- Scope every build: `-p <crate>`. Prefer `check` over `build`, and run tests only for crates you changed plus their direct dependents.
- The workspace `default-members` excludes the GPUI crates (`console-ui`, `console-render`, `apps/console`). Only touch them with an explicit `-p` when your work package needs them.
- No `--release` builds (cargo-slot refuses them) unless `CONSOLE_ALLOW_RELEASE=1` is set by the lead in M5.
- Don't vendor dependencies, download toolchains, or add heavy dependencies without justification in your report. Prefer crates already in `[workspace.dependencies]`.
- Fuzzing and long benchmarks are time-boxed: `-max_total_time=300 -rss_limit_mb=1024` unless the brief says otherwise.
- Don't launch GUI apps or long-running servers and leave them running. Kill anything you start.
- If cargo-slot reports low disk, run `scripts/disk-gc.sh` and retry once. If disk is still low, stop and report.

## Ownership and git

- Subagents work in their own git worktree on their own branch. Modify **only the owned paths** in your brief. If you need a change elsewhere, especially in `console-domain`, `console-protocol`, root `Cargo.toml`, or CI scripts, put it under "Contract change requests" in your report instead of making it.
- New dependencies go in `[workspace.dependencies]` and are referenced with `dep.workspace = true`. Licenses must pass `cargo deny`; no AGPL/GPL.
- Commit your work on your branch with conventional messages. Never push. Never rewrite `main`. Never merge into `main` (the lead does that).
- Subagents MUST NOT spawn other subagents.

## Engineering standards

- Rust edition 2024, stable toolchain pinned in `rust-toolchain.toml`. `#![deny(unsafe_op_in_unsafe_fn)]`; every `unsafe` block has a `// SAFETY:` comment.
- Errors: `thiserror` in library crates, `anyhow` only in binaries and tests. No `unwrap()`/`expect()` in daemon or library code paths except on proven invariants, with a comment.
- Logging: `tracing` with structured fields. Never log terminal output content or secrets at info level or above.
- Domain and protocol crates have no GPUI and no I/O. UI crates never touch PTYs or VT-library internals (spec §12).
- Prefer simple, explicit code over clever abstractions. No speculative generality beyond what the spec requires for the current milestone.
- Public items get doc comments that reference the spec section they implement.

## Testing

- Write tests first or alongside the code: unit tests, plus `proptest` for state machines and trees, plus integration tests in `integration-tests/` for cross-crate behavior. Run them with `scripts/cargo-slot nextest run -p <crate>`.
- Every MUST in your spec sections needs a test, or a note in the report explaining why it can't be tested yet.
- **Never** weaken assertions, delete failing tests, add `#[ignore]`, or hard-code values to make a test or benchmark pass. If something is genuinely blocked, report `PARTIAL`/`BLOCKED` with evidence.
- GPUI tests use the headless test context. Don't depend on a display unless the brief says one is available.

## Definition of done (per work package)

All of the following, run through `scripts/cargo-slot` and with output quoted in the report:
1. `cargo fmt --all --check` passes.
2. `scripts/cargo-slot clippy -p <crates> --all-targets -- -D warnings` passes.
3. `scripts/cargo-slot nextest run -p <crates>` passes, including the required tests from the brief.
4. No new `todo!()`, `unimplemented!()`, or `#[ignore]` in owned paths (unless the brief allows it).
5. The work is committed on the WP branch, and the worktree is clean.

## Subagent report format (≤ 300 words)

```
WP: <id> | Status: DONE | PARTIAL | BLOCKED
Branch: <name>   Worktree: <path>   Commits: <short shas>
Summary: <≤10 lines, what now works>
Spec coverage: <§ / F-ids implemented; any MUSTs not covered and why>
Evidence: <exact gate commands + results, e.g. "nextest: 142 passed, 0 failed">
Deviations / ADR proposals: <or "none">
Contract change requests: <or "none">
Follow-ups: <or "none">
```

## Workspace setup (lead, M0)

Root `Cargo.toml` MUST include (the values save disk and RAM):

```toml
[workspace]
resolver = "3"
members = ["apps/*", "crates/*"]
default-members = [ # everything except the GPUI crates and apps/console
]

[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false
opt-level = 1

[profile.release]
lto = "thin"
strip = "debuginfo"
```

Additional M0 setup:
- `deny.toml` with the license allowlist.
- `rustfmt.toml`.
- `.config/nextest.toml` with a `ci` profile that has `fail-fast = false`.
- `.gitignore` containing `target/`, `.console-dev/`, `.claude/worktrees/`.
