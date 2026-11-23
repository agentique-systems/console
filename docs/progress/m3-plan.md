# M3 plan: Notebook features and Linux

Date: 2026-11-21. Drafted by a planning agent, edited and adopted by the lead (lead edits: the
starting point's Scenario H line, and the questions for the human, which the lead narrowed to four). Spec `docs/spec/Console_Specification_v2.1.md` §17:

> **M3 — Notebook features and Linux.** Run again in place, run history, Markdown cells, runbooks, run all, compare runs, CROP and `console show`, recognized output views, WSL2 kernels (Spike E part 2), paths, profile detection, multiple windows. Linux joins the gates.
> *Exit:* Scenarios B, I, J, K, P, Q pass on Windows and Linux (P, Q are Windows-specific); Spike S passes on both.

**Requirements in scope:**
- F-024 to F-029, F-032, F-038, F-039, F-040.
- F-044: `console show` and `console runbook`, plus `console daemon status|stop`, which the daemon already serves.
- F-004 (zsh and fish at Full level) on Linux.
- §13.1 rule 2: Linux enters its phase in M3. At M3 exit, every P0 requirement that passes on Windows must also pass on Linux. Linux must also have the same gates as Windows.

## Starting point

The starting point is `lead-int6`: main plus M2-15 and M2-16, about to merge.

### Where M2 ends

- **M2 exit was "not met".** 21 of 24 P0 rows pass on Windows (`docs/progress/m2-exit.md`).
- **M-08 median is 47.6 MB/s** over three confirming runs (43.7, 52.2, 47.6). The spread between builders is about 15 %.
  - The host stage alone runs at 53–61 MB/s. The engine alone runs at 74–87.
  - The end-to-end flood is now bounded by the daemon's output credit round trip. The host waits for credit 26 % of the time: the 1 MB window returns 256 KB once the store thread has written the lines (ADR-114, `bench.md` "M2-16").
- **Scenario H's window part was re-run** (desktop 20261121-200143-8a3c, `bench` profile): typing in
  the other notebook during the flood p95 111.6 ms against 62.9 ms idle (ratio 1.77, within × 2), memory
  within the model, the finished cell shows its end, "earlier output removed" and the head reached by
  Ctrl+Home, find near the end of 5.2 M lines in 0.6 s. Two window checks failed and are fixed in M2-15b:
  the find bar wraps its query a character per line in a narrow pane (the match is counted but not
  shown), and the "N lines hidden" row lies below a head taller than the pane.
- **M-03 is inconclusive.** Software rendering on the desktop builder gives a frame floor of about 47 ms.
- STATUS questions 4, 5 and 6 are still open for the human.

### Notebook features: what the contract and daemon already have

| Item | State |
|---|---|
| Insert, edit, move and delete a cell; Markdown cells; `run_cell` (run again, and edit-and-run through the cell's draft); `cancel_run`; `clear_output`; `RunOrigin::{User, Runbook}`; `CommandCell { text, draft, runs }` | Already in C-2.0 (`client.proto` InsertCell…ClearOutput; `common.proto` CommandCell, MarkdownCell, RunOrigin) |
| Serving those requests | The daemon serves all of them (`apps/consoled/src/notebook/requests.rs:97-102`). `run_cell` queues a run on any cell, with origin User |
| Run again in the GUI | Offered by any finished cell's header button. Keyboard and palette reach only the last command (`notebook/pane.rs:1015`, `:1612`) |
| Run history in the GUI | Only an "N earlier runs" label; the runs cannot be browsed (`cell/model.rs`) |
| Markdown cells in the GUI | Shown as raw source (`notebook/model.rs:177`, `pane.rs:1943`). No editing, no insert or move UI, no compare |
| Pin and keep | The store has `output_streams.kept` (schema v5) and `Txn::set_output_kept`, but there is no request to set it |
| Rich output | Nothing exists: no `console-crop`, no output items, no asset serving. The store already has content-addressed blobs (`console-store/src/blob.rs`) |
| CLI | `apps/console/src/main.rs` has GUI flags only and no subcommands. It is one binary with no `windows_subsystem` attribute, which does not meet the GUI/CLI split in §13.3 |
| Links and file drop | The GUI has no link opening and no file drop |

### Linux today

**What works:**
- The gates run the whole workspace on linux-arm64, including `--gpui` (520 tests on GPUI's test platform).
- Headless scenarios pass 20 of 22. D and E fail because the image has no `nvim` and no `python3` (m2-exit open point 8).
- O and R pass with a real `sshd`.
- bash, zsh and pwsh pass the contract suite at Full level (M0-04).

**What is missing:**
- **No real window has ever opened on Linux.** The desktop drivers use PowerShell and UI Automation and are Windows-only (`apps/console/tests/scenarios.rs` skips with `#[cfg(not(windows))]`).
- **Linux key events are thin.** They carry only GPUI's modifier booleans: no modifier side, physical key or shifted character (`console-ui/src/keys/native.rs`).
- **fish does not run integrated.** `first_run::level_of` maps fish to Prompt level, but `console-kernel/src/bootstrap.rs` has no Prompt plan for fish on POSIX (`UnsupportedShell`). The Full kernel `scripts/kernel.fish` exists but was not adopted, because programs that fish starts inherit the kernel channel (K.md).
- **The systemd path is untested.** `console-platform/src/spawn/unix.rs` already starts the daemon with `systemd-run --user --scope` and falls back to `setsid`. The builder's `runner` user has no systemd user manager, so that path has never run.
- **Linux M-08 is unknown after M2-16.** The last measurement was 41–43 MB/s on c7g.4xlarge with stores in `/dev/shm` (run 20261121-183153-f081 at `4995e4a`). That commit does not contain M2-16's host changes; I checked: `fbf2a6c` is not an ancestor of it.
- **Linux image gaps.** The image has zsh, fish, musl-tools, the musl targets and GPUI's build libraries. It has no nvim, python3, pwsh, display server, Mesa or AT-SPI. There is no linux-x64 image, although `remote run --os linux-x64` exists.

### WSL today

- `crates/console-wsl` holds about 6.9 k lines of pure logic carried over from v1: `path`, `uri`, `quote`, `channel`, `flow`, `install`, `distro`. Its system tests are skipped without WSL.
- There is no `apps/console-wsl-agent`.
- `console-host` refuses a non-Host environment (`apps/console-host/src/kernel.rs:376-382`, `EnvironmentUnavailable`).
- Profile detection reads distributions from the Lxss registry key only (`console-platform/src/profiles.rs`), and `first_run::profile_of` skips them.
- The domain already has `ExecEnv::Wsl`, `EnvPath::Wsl` and `LostReason::WslStopped`.

### Multiple windows today

- The GUI opens one window, but each `open_main_window` creates its own `DaemonConnection` (`console-ui/src/lib.rs:309`). So two windows would be two clients.
- The daemon's `SizeAuthority` works per connection (`apps/consoled/src/serving.rs:142`).
- Letterboxing already exists (`pane.rs:27`, `:304`).
- **Mismatch with the spec:** the GUI claims size authority when a pane's live region gets focus (`pane.rs:424`). §7.6 and Scenario K say the size follows "the most recently focused window that **typed**". Focus alone should not move the size.

### The build farm today

- Windows desktop builders exist; Linux builders run one job each and have no display.
- Candidate instance families are c6i, c7i, m6i, m7i and r6i (`xtask/src/remote/prices.rs`). The cheapest-first choice usually lands on a 6i type, and 6i does not support nested virtualization.

**[added 2026-11-23] Human decision: macOS is deferred entirely** (no macOS work, tests, builders or exit rows; M4 targets Windows, Linux and WSL2; everything else stays). The spec text is unchanged and this overrides its macOS parts.

## Lead decisions for M3

Items marked **[added]** are my proposals. Everything else comes from the lead's brief.

### 1. Contract C-2.3 first, as one small package (client 2.3, host 1.3)

Already in C-2.0 and **not** repeated here: insert and move cell, Markdown cells, run again, edit and run.

C-2.3 adds:

**a. Runs**
- `set_run_marks {run, pinned, bookmarked}`. Pinned and bookmarked runs are kept, and retention prunes them last (§3.4, §10.3; M2-06).
- `Run.pinned` and `Run.bookmarked`.
- **[added, M2-06]** `OutputSize.removed`: none, retention or cleared. This lets the GUI show "earlier output removed" and "output removed by retention" truthfully.

**b. Run batches**
- `run_cells {document, cells[], continue_on_failure}` covers run all, run from here and run selection (§3.6).
- The daemon queues the whole batch in one transaction. When a batch run ends Failed or Interrupted, it withdraws the rest of the batch atomically (no race in the client).
- The confirmation dialog stays a client duty, and it is always shown (§21.6).

**c. Imported cells**
- `CommandCell.imported`. It is cleared when the cell is first run or edited.
- A run of an imported cell has origin `Runbook`, which the header shows as a marker (§3.4, §3.7).

**d. Runbook import**
- `import_runbook {workspace, title, profile, cells[]}` creates the surface and its document with all cells atomically. It is bounded to one frame.
- Parsing happens in the client. Export is client-side only.

**e. Rich output (§9.1)**
- `OutputItem` descriptors are part of document metadata (sync kind 1). Each holds: id, kind, schema_version, fallback text (bounded), state ok or error, payload size, asset references, and provenance (kernel session, run, producer PID).
- `fetch_item` returns the payload (at most 1 MB, which fits a frame) and `fetch_asset {asset, offset, len}` returns assets in chunks. Both are fetches (§7.3), so there is no new sync kind (§7.4).
- `search` covers the fallback text.

**f. Workspace settings and the clipboard**
- `get_workspace_settings` and `set_workspace_settings {workspace, expected_revision, clipboard: Ask|Allow|Deny}`.
- **Settle on a setting change:** when a new setting decides an open clipboard question, the asked clients get `clipboard_settled` (the M2-01 follow-up).

**g. [added, M2-02] Workbench stream**
- `subscribe_workbench` sends workspace, view, surface and profile created, changed and deleted events, with revisions. Today clients only re-list, which two windows and `console ls` cannot rely on.
- Kernel-session subscribers are told when a deleted surface's sessions go.

**h. Profiles**
- `detect_profiles` re-detects on demand (F-040) and `set_default_profile` changes the default.
- Profiles with `ExecEnv::Wsl` are stored and served.

**i. [added] Paths and links**
- `translate_path {path: EnvPath, to: ExecEnv}` and `resolve_link {kernel_session, uri}` (§13.4). For WSL kernels the daemon answers through host and agent. Quoting for the target shell is client-side.

**j. [added] Typing indicator data**
- `KernelSessionChanged` carries the time of the last input and whether it came from this connection. This feeds the "another client typed in the last 10 s" indicator (§4.6, Scenario K).

**k. Daemon control (M2-07)**
- `HelloAck` and `DaemonStatusReply` gain `build` and `build_installed`.
- `StopDaemon` gains `hand_over`: the daemon exits without ending any kernel, and its hosts wait for the next daemon. This is an upgrade without a kill.

**l. Host protocol 1.3**
- `crop_item` and `crop_asset_part`, from host to daemon: credited, reliable, and ordered with run events.
- `translate_path` and `resolve_link`.
- A WSL launch's `kernel_hello` reports the distribution's shell and user.

**Rules:** an older connection gets `UNSUPPORTED` for every new request. Until M3-08 and M3-11 land, `consoled` answers `UNSUPPORTED` too. The `console-client` stand-in daemon (`fake`) learns all of it.

### 2. Linux joins early

**The Linux desktop builder [added: mechanism]**
- The gate runs X11 under Xvfb, rendered by Mesa's software Vulkan (lavapipe) through GPUI's wgpu backend. The pinned GPUI uses `gpui_linux` and `gpui_wgpu`, with the `wayland` and `x11` features enabled in `console-ui/Cargo.toml`.
- The driver types through XTEST (`xdotool`) and reads the window through AT-SPI (the `atspi`/`zbus` crates are already in `Cargo.lock` via `accesskit_unix`). This is also the path Orca uses.
- Screenshots are taken every 5 s, like the Windows desktop builders.
- Wayland gets a second, smaller pass on a headless sway (pixman renderer, `wtype`, `grim`), because §13.2 names both X11 and Wayland.

**The rest of decision 2**
- M1 and M2 scenarios A, C–H, L, M, O, R and W are ported to the Linux driver.
- zsh and fish run at Full level (F-004).
- The daemon autostarts through systemd user units (§6.8).
- Packaging stays in M4.

**[added]** Spike I is repeated on Linux, because §19.2 says spikes repeat when a platform enters its phase. It covers IBus composition at the caret, dead keys and AltGr (de, pl, sv), modifier sides, CLIPBOARD and PRIMARY selection, OSC 52, and AT-SPI editable text with polite announcements.

**[added]** A fresh-machine check on Ubuntu 24.04 (README steps, `xtask ci`, a dev window). This is F-047 parity with M0-24.

**[added]** The Linux reference stays c7g.4xlarge (arm64). One x86_64 Linux pass runs at exit (Scenario A, headless H, M-08), so that "x64" in §13.2 is not compile-only.

### 3. The M-08 margin goes into Spike S

- **Target:** a Windows median of at least 55 MB/s over three fresh exclusive c7i.2xlarge runs. Linux must reach at least 50 MB/s and should aim for 55.
- **Shorter credit round trip:**
  - return credit per written message instead of per 256 KB;
  - or a shorter path from the store thread for writes.
  - The window and durability stay as they are (§10.3, ADR-114).
- **More host headroom:**
  - pipeline the engine over two threads: the emulator on one, line encoding and framing on the other;
  - this matters most on arm64.
- **Then Spike S:** 10,000 cells and 1,000,000 lines in one surface, and 20 surfaces × 100 MB, measuring M-06, M-08 and M-10 on both platforms.
- **[added]** Day 0: the lead runs one Linux M-08 now (`xtask bench --os linux-arm64 --metric M-08`, about $0.3) to size the Linux gap.
- **Day-0 result (lead, run 20261121-202401-c99a at ee62e7c, c7g.4xlarge, scratch volume):** Linux end
  to end **32.3 MB/s**. The pseudoterminal stage is the slowest (53.5 MB/s, against 169 on Windows),
  and the session host sends 221,698 messages of 1.3 KiB on average (Windows: ~8,800 of 31 KiB): it
  frames each small pty read alone. The engine alone runs at 87–101 MB/s and the store thread at
  107, so M3-07's Linux half is the pty reader (larger reads, fewer wake-ups) and batching reads into
  full messages, then the credit round trip.

### 4. A UI-improvement work package (M3-16)

The work package takes the human's list as its input. That list is not known yet.

Known items:
- A finished long cell did not scroll to its end (fixed in M2-15; verify in the window).
- The accessibility text holds only the rows shown.
- Header buttons clip in narrow panes (M2-04 follow-up).
- Passthrough has no command to leave it.
- Palette commands act on the "last command", not the focused cell.
- The keymap reloads only by command.
- The window is sluggish under a flood with software rendering.
- `root.rs` is 2,959 lines and `notebook/pane.rs` is 2,206 lines; split them where the items touch them.

### 5. WSL2: Spike E part 2, Scenarios P and Q

**The agent.** It is the `apps/console-wsl-agent` app. In §14.1 and in the existing hygiene and os-cfg allow-lists it is named `console-wsl-agent`; the lead's brief called it a crate.
- It is a static, pure-Rust musl binary for x86_64 and aarch64 (§13.5).
- It is built by `cargo xtask wsl-agent`.

**Builders.** WSL2 needs nested virtualization. AWS has supported it on *virtual* (non-metal) instances since February 2026, on these families:
- M7i, M7i-flex, M8i, M8id, M8i-flex;
- **C7i**, C7i-flex, C8i, C8id, C8i-flex;
- R7i, R7iz, R8i, R8id, R8i-flex, X8i;
- I7i, I7ie.

More details:
- Hyper-V is a supported L1 hypervisor, and WSL2 is named as a use case. There is no extra cost.
- It is enabled at launch with `--cpu-options NestedVirtualization=enabled`. On Windows this disables Credential Guard/VSM automatically.
- Our Windows reference type, **c7i.2xlarge**, supports it. **m7i.2xlarge** (32 GiB) serves desktop runs.
- The 6i types the farm usually picks do **not** support it.
- So **no bare metal is needed** (see sources below).

**[added] The plan for builders:**
- A `--wsl` farm option restricts launches to nested-capable 7i families and enables nested virtualization.
- A separate Windows image has Virtual Machine Platform and the pinned WSL package, with a pinned Ubuntu 24.04 rootfs (SHA-256).
- Each run imports the distribution as `console-runner`, with a non-root default user.
- `--desktop --wsl` combines with this.

**If WSL2 cannot run on our builders**, fall back step by step:
1. If the batch logon fails, use the desktop builder's interactive logon.
2. If nested virtualization fails, ask the human for a bare-metal fallback: c7i/m7i.metal-24xl Windows, about $8–9 per hour on demand (estimate), capped at about 4 hours per day of WSL runs.
3. If both are refused or fail, P and Q stay **"pending"** (§13.1 rule 6). The evidence is then:
   - the agent and its relay tested natively on Linux, against a test host over pipes using the same session engine;
   - the Windows host's WSL backend tested against a Windows stand-in agent that speaks the same protocol;
   - translation unit tests.
   M3 then exits "not met (P, Q pending hardware)". A human-run check on the human's PC would be offered once the local WSL works; `COMMON.md` says it is currently unusable.

**[added]** The host ↔ agent protocol ("A-1") lives in `crates/console-wsl`, alongside the v1 `channel`/`flow` code it replaces. It is declared and reviewed by Spike E part 2, not by C-2.3, because host and agent always ship as one build and the host installs its own agent version.

### 6. Multiple windows (F-032, Scenario K)

- Commands: "New window", "Move pane to new window" and "Show surface in window".
- Each window is its own connection, so size authority works per window.
- **Authority rule:** a window becomes the size authority on its first keystroke after focus, not on focus alone. This fixes the `pane.rs:424` mismatch, and the `claim_authority` semantics stay unchanged.
- The §4.6 "another window typed" indicator appears.
- **[added]** Which windows show which views is GUI cache state, restored by the GUI (§10.4: the GUI's own cache). It is not daemon state (§2.2).

### Further additions [added]

7. **CROP endpoint in the session host** (ADR-115, written in M3-01).
   - Each kernel session has its own private endpoint: a named pipe with a user DACL and first-instance creation, or a Unix socket in the 0700 runtime directory. The host serves it and generates the token.
   - The token is never stored and becomes invalid when the session ends. Items go to the daemon over host 1.3; the daemon validates them again before storing.
   - Reasons:
     - inside WSL the agent serves the socket and relays to the host (§9.1), so the path is the same for native and WSL;
     - the endpoint survives daemon restarts;
     - the session state belongs to the host (§6.3).
   - Alternative: an endpoint in the daemon.
8. **Rich parsing, Markdown and diff placement.**
   - `crates/console-crop` (§14.1) holds the CROP schema, validation, limits and the CSV/TSV/JSON → table conversion. It is pure, with no I/O and no GPUI.
   - The `console show` CLI, the host, the daemon and the GUI's recognized-output views all use it. `console-ui` → `console-crop` is a new §14.2 dependency rule (hygiene `deps.rs`, ADR).
   - Markdown is parsed in `console-ui` only, with `pulldown-cmark` (MIT): one renderer for Markdown cells and `console.markdown` items.
   - The compare-runs diff lives in `console-document-view`.
9. **Runbooks: one kernel per surface.**
   - The import picks the profile that matches the most fenced blocks, or the user's choice in the open dialog.
   - Blocks for other kernels become Markdown cells with a notice (§3.7).
   - Runbook parsing and export live in `console_client::runbook`, shared by the GUI and the CLI.
10. **Windows CLI binary split** (ADR in M3-10).
    - `console.exe` becomes the console-subsystem CLI. Without a subcommand it starts the GUI binary detached.
    - The GUI becomes a separate Windows-subsystem binary (§13.3).
    - `console show` must block and write to stdout inside a kernel, which a GUI-subsystem binary cannot do.
    - `console_platform::builds::UNHELD_PROGRAMS` and the trial packaging follow.
    - The name needs the human's agreement (question 6).
11. **Fuzzing.** The stable toolchain has no libFuzzer. M3 adds property-based "fuzz-style" tests for CROP JSON, runbook and Markdown parsing, and image limits. The 72 CPU-hour campaign is M4 (question 8).
12. **M-06 on EC2.** Without a GPU, M-06 is measured as the frame's CPU time inside the process (layout, prepaint, paint), plus the screen probe. Both are labelled "indicative". The GPU question (open question 5) stays.
13. **Linux joins the merge gates from phase 2.** Every merge batch then runs a Linux desktop smoke: Scenario A plus one live cell.

## Work packages

**Lanes.** At most two EC2 lanes run at once (A, B). The lead's bakes, gates and trial builds take a lane slot while the other lane's work package is in review. Review agents are read-only and use no lane. "Review: yes" means an independent Opus review.

| WP | Title | Model | Depends | Owned areas | Size | EC2 est. | Review |
|---|---|---|---|---|---|---|---|
| M3-01 | Contract C-2.3 (client 2.3, host 1.3) and ADR-115 (where the CROP endpoint lives) | opus | lead-int6 merged | `crates/console-protocol/**`; `crates/console-domain/**`; `crates/console-client/**` (API, `fake` stand-in); `docs/protocols/{client,host}.md`; `apps/consoled/src/notebook/requests.rs` (UNSUPPORTED stubs only); `docs/decisions/ADR-115-*` | M | $1–2 | yes |
| M3-02 | Farm for M3: Linux desktop builders, Linux images (arm64 rebake, x64 new), WSL-capable Windows builders | opus | — | `xtask/src/remote/**`; `xtask/src/ci.rs` (Linux desktop smoke step); `docs/infra/remote.md`; `apps/console/tests/linux_smoke.rs` | L | $6–9 (lead bakes included) | yes |
| M3-03 | Linux window: AT-SPI/XTEST desktop driver; scenarios A, C–H, L, M, O, R, W on Linux; Spike I on Linux; Wayland smoke | opus | M3-02 | `apps/console/tests/linux/**`; `apps/console/tests/{scenarios,workbench}.rs` (platform dispatch); `integration-tests/tests/scenarios_m1.rs`; `crates/console-ui/src/{keys/native.rs, clipboard*}` plus Linux fixes agreed with the lead; `vendor/patches/gpui_linux.diff` if needed; `docs/progress/spikes/I.md` (Linux part); `docs/progress/m3-linux-p0.md` | XL | $3–5 | lead + desktop; yes if a GPUI patch is needed |
| M3-05 | Linux kernels and lifecycle: zsh and fish at Full level with their completion; systemd user units; session environment; M-05 end to end on Linux; fresh Ubuntu check | opus | M3-02 | `crates/console-kernel/**`; `apps/console-host/tests/{full,prompt}.rs`; `apps/consoled/src/notebook/first_run.rs` (`level_of`); `crates/console-platform/src/{spawn/unix.rs, procenv/**, profiles/unix_rules.rs}`; `benchmarks/tests/m05e2e.rs`; `xtask/src/bench.rs` (e2e on Linux); `xtask/src/remote/fresh.rs` (Linux); `docs/progress/spikes/K.md` | L | $1.5–3 | yes (kernel channel) |
| M3-07 | M-08 margin: credit round trip, host pipelining; Windows median ≥ 55, Linux ≥ 50 | opus | — | `apps/consoled/src/{storage.rs, hosts/**, notebook/kernels.rs}` (output and credit path); `crates/console-store/src/output/**`; `apps/console-host/src/**` (data path); `crates/console-session/src/engine.rs` (output path); `crates/console-terminal/**` (performance only); `benchmarks/tests/flood.rs`; `docs/progress/bench.md`; ADR-114 addendum | L | $5–8 | yes |
| M3-08 | Daemon serves C-2.3: run batches, run marks, imported cells, runbook import, workspace settings with Settle, workbench stream, profiles on demand, `hand_over`, build fields, removed-by | opus | M3-01 | `apps/consoled/src/{notebook/**, hub/**, conn.rs, control.rs, ops.rs}` (not `hosts/`, not the output path); `crates/console-store/**` except `output/**` (schema v7); `integration-tests/{src/notebook.rs, tests/notebook_features.rs}` | L | $2–3 | yes |
| M3-09 | Iterate and notes in the window (Scenario B on C-2.0): run again on any cell by keyboard, edit and run, run history, compare runs, Markdown rendered and edited, insert and move, focused-cell commands | opus | — (C-2.0) | `crates/console-ui/src/{cell/**, notebook/**, commands.rs, palette.rs}`; `crates/console-document-view/**` (history model, diff); `apps/console/tests/{notebook.ps1, workbench.ps1}` (`-Scenario B`) | L | $3–4 | lead + desktop |
| M3-10 | Runbooks and C-2.3 in the window, and the CLI: open, import and export, run all / from here / selection with confirmation, imported markers, pins and bookmarks, workspace clipboard setting; `console runbook`, `console daemon status\|stop`, `console ls`; Windows CLI binary split | sonnet | M3-08, M3-09 | `crates/console-client/src/runbook.rs`; `apps/console/src/**` (CLI); `crates/console-ui/src/{notebook/runbook.rs, workbench/dialog.rs, settings}`; `xtask/src/remote/trial.rs` (package the CLI); ADR (binary split) | M | $2–3 | lead + desktop |
| M3-11 | CROP engine and `console show`: `console-crop`, per-session endpoint and token in the host, host 1.3 items and assets, daemon store and serving, search and export of fallback text | opus | M3-01, M3-08 (schema order) | `crates/console-crop/**` (new); `apps/console-host/src/crop.rs`; `crates/console-platform/src/ipc/**` (per-session endpoint); `apps/consoled/src/{notebook/items.rs, hub/items.rs}`; `crates/console-store/**` (items, assets quota and LRU, schema v8); `apps/console/src/cli/show.rs` | L | $3–4 | yes (security) |
| M3-12 | Rich output in the window: sortable table, image, Markdown, text, error item; recognized JSON/CSV/TSV/Markdown views (F-029) | opus | M3-11, M3-09 | `crates/console-ui/src/rich/**` (new); `crates/console-ui/src/cell/**` (view switch); `crates/console-document-view/**` (item heights); `apps/console/tests` (J driver) | M | $3–4 | yes (decoding quotas) |
| M3-13 | Spike E part 2: WSL agent, protocol A-1, host relay backend, Full kernels inside WSL, CROP relay, lifecycle, fallback, measurements | opus | M3-02 (WSL builders for the end-to-end half) | `apps/console-wsl-agent/**` (new); `crates/console-wsl/**`; `crates/console-pty/src/wsl*.rs` (new backend); `apps/console-host/src/kernel.rs` (WSL launch); `xtask/src/wsl.rs`, `xtask/src/main.rs` (subcommand); `xtask/src/hygiene/**` (os-cfg list); `docs/progress/spikes/E2.md`; ADR for D-12 | XL | $5–7 | yes |
| M3-14 | WSL2 and paths in the product (F-038, F-039, F-040; Scenarios P, Q) | opus | M3-13, M3-11, M3-08 | `crates/console-platform/src/profiles/**`; `apps/consoled/src/notebook/first_run.rs` and profile serving; `crates/console-wsl/src/{path,uri,quote}.rs`; `crates/console-ui/src/notebook/{drop.rs, links.rs}`; `apps/console/tests` (P and Q drivers) | L | $4–6 | lead + desktop |
| M3-15 | Multiple windows and size authority (F-032, Scenario K) | opus | M3-08, M3-03 | `crates/console-ui/src/{lib.rs, root.rs, workbench/**, daemon/**}`; GUI cache; `apps/consoled/src/serving.rs` (authority rule only); K drivers on both OSes | M | $3–4 | lead + desktop |
| M3-16 | UI improvements: the human's list plus the known items | sonnet | the human's list | `crates/console-ui/**` by item (not `root.rs` or `workbench/**` while M3-15 runs) | M | $2–4 | lead + desktop |
| M3-17 | Spike S on Windows and Linux (M-06, M-08, M-10; flat IPC; pruning; fetch latency); H window part; baselines saved from one commit | opus | M3-07, M3-03 | `benchmarks/tests/{scale.rs, flood.rs}`; `crates/console-ui` (frame timer behind feature `profile`); `apps/console/tests` (scale drivers); `xtask/src/bench.rs`; `docs/progress/spikes/S.md`; `docs/progress/bench.md` | L | $6–10 | yes (findings) |
| M3-18 | M3 exit: B, I, J, K (Windows, Linux), P, Q (Windows with WSL), Spike S, Linux P0 parity, x86_64 Linux pass, gates, exit report | sonnet | all | `docs/progress/m3-exit.md`; driver fixes | M | $6–9 | lead |
| Lead | Merge gates (about 12 batches), trial builds (4), bakes, day-0 probes | — | — | — | — | $12–15 | — |

M3-04 and M3-06 were folded into M3-03 and M3-05 to keep the lanes short. The IDs are kept free so the lead can split them back out.

### What each work package must deliver ("done when")

- **M3-01.** All items of decision 1 exist in the proto files and Rust types, with validation, limits, version rules and the stand-in daemon, with tests. `client.md` and `host.md` are updated, ADR-115 is written, and the review approves.

- **M3-02.** The work package writes the code; the lead runs the bakes.
  - `remote run --os linux-arm64|linux-x64 --desktop` provides:
    - Xvfb and a D-Bus session with the AT-SPI bus;
    - screenshots every 5 s;
    - an optional sway-headless mode;
    - an optional user manager (`loginctl enable-linger runner`).
  - The Linux images gain: nvim, python3, pwsh, Mesa (lavapipe), Xvfb, xdotool, ImageMagick, at-spi2-core, dbus, ibus with mozc, Noto CJK and emoji fonts, sway, wtype and grim.
  - `remote run --os windows [--desktop] --wsl` launches on nested-capable 7i types with nested virtualization enabled, from a `windows-wsl` image:
    - VirtualMachinePlatform and WSL enabled;
    - the WSL MSI and an Ubuntu 24.04 rootfs, both pinned by SHA-256;
    - the distribution imported as `console-runner` with a non-root default user;
    - the musl targets for the agent build.
  - **Acceptance:**
    - a GPUI window opens on Linux X11 and sway, with a screenshot and an AT-SPI read;
    - `wsl -d <distro> -- uname -a` and `wsl --shutdown` work from both the batch logon and the desktop logon.
  - The threat model in `remote.md` is updated for nested virtualization.

- **M3-03.**
  - **Scenarios:** A, C, D, E, F, G, H (window part), L, M, O, R and W pass on the Linux desktop builder with named checks and screenshots. The M2-04 keyboard-only walk passes. Scenario A passes on sway.
  - **Spike I on Linux:** the cases are recorded in `I.md` with their gaps and patches:
    - dead keys for de, pl and sv;
    - AltGr;
    - Japanese IBus composition at the caret;
    - modifier sides;
    - CLIPBOARD and middle-click PRIMARY;
    - OSC 52;
    - AT-SPI editable text and polite announcements.
  - The Linux P0 checklist draft is written.

- **M3-05.**
  - **fish:** fish passes the kernel contract suite at Full level, with the channel kept from programs it starts (K.md's `begin…end` wrapping), or the report states the gap and §13.6 keeps its row (question 7). Completion works through zsh's and fish's own systems.
  - **systemd:** a daemon started from a user session lands in its own transient unit and survives the launcher's scope being stopped. §6.9 (logind `KillUserProcesses`) is documented.
  - **Environment:** the Linux session environment is captured (§6.7).
  - **M-05:** bash, zsh, fish and pwsh end to end on Linux stay at or below 15 ms p95.
  - **Fresh machine:** a fresh Ubuntu 24.04 machine follows the README unmodified.

- **M3-07.**
  - **Targets (three fresh exclusive runs each):**
    - Windows median ≥ 55 MB/s;
    - Linux median ≥ 50 MB/s.
  - **Unchanged:** acknowledgements still follow durability; a headless live cell's p95 stays within twice its idle p95.
  - `bench.md` holds the steps and the stage counters, with the ADR-114 addendum.

- **M3-08.**
  - Every C-2.3 client request is served, with hub, store and integration tests:
    - a property test of batch stop-at-first-failure over random statuses;
    - pinned runs pruned last;
    - an atomic, bounded runbook import;
    - workspace settings persisted, with Settle;
    - workbench stream ordering and resume (re-list on another instance ID);
    - a Scenario R variant using `hand_over` without a kill.
  - The store migrates forward to v7.

- **M3-09.**
  - On Windows, the desktop driver's `-Scenario B` passes on a fixture crate with a failing test, using the real `cargo test` and `cargo test parser`:
    - a higher execution number;
    - the earlier run with its full output one click away;
    - the two runs side by side and as a text diff.
  - Markdown cells are rendered without raw HTML or remote images; links open only on user action. Cells can be edited, inserted and moved by keyboard and palette. Trial 5 shows all of it.

- **M3-10.**
  - Scenario I passes headless and on the Windows desktop:
    - three `pwsh` blocks;
    - nothing runs on open;
    - Run all lists the three commands, then stops at the first failure.
  - Exporting and importing again keeps the cells.
  - The CLI works: `console runbook open|export` and `console daemon status`, from inside a kernel and from a plain terminal.
  - **[added after M3-11's review, F10]** The CLI (`console show`, `runbook`, `daemon`) is a binary without GPUI on every platform, so that `console show` runs inside a WSL2 distribution without GPUI's shared libraries (§9.2); the Windows split of decision 10 follows the same line.
  - **[added after M3-08's review, F3]** `console-client` starts the newest installed daemon build of its channel, ordered by (installed, name), never simply its own build's. Test: after `hand_over`, an older client reconnecting first still starts the newest build.

- **M3-11.**
  - **Scenario J, headless:** `console show results.csv` attaches a table to the run that ran it. The fallback text is searchable and exportable.
  - **Refusals:** an invalid payload and an oversized one (over 1 MB, or an asset over its quota) become error items. A token from another session or from an ended one is refused, and nothing crashes.
  - **Provenance:** each item records its producer's PID.
  - **Outside Console,** `console show` prints text.

- **M3-12.**
  - **On the Windows desktop:**
    - the J table is sortable by mouse and keyboard;
    - images are decoded off the UI thread within quotas (§9.5);
    - the error item shows its fallback text.
  - **Recognized output views:** they appear only for whole finished output of at most 10 MB, and they never change the stored output.

- **M3-13.** `E2.md` and the ADR record:
  - **The agent:**
    - it is installed under a versioned name in a per-user directory;
    - its checksum is verified before every start;
    - it never runs as root;
    - the default shell is read from `/etc/passwd`.
  - **Kernels and lifecycle:**
    - Full-level bash and zsh inside WSL use the POSIX scripts;
    - interrupt, terminate and kill are mapped;
    - `wsl --shutdown` turns sessions into `Lost(WslStopped)`.
  - **Fallback:** `wsl.exe` under ConPTY at Prompt or Raw level, labelled as fallback.
  - **Measurements:**
    - agent start-up cost per kernel session;
    - M-05 and M-08 for both agent and fallback mode;
    - M-03, indicative only;
    - fidelity cases: markers, OSC and DEC 2026.
  - **Inside the distribution:** CROP goes through the agent's socket, and paths go through `wslpath`.

- **M3-14.**
  - **Scenario P** passes on a WSL desktop builder:
    - a detected "Ubuntu (WSL)" profile;
    - Full level and the WSL tag;
    - `console show` inside the distribution;
    - the kernel survives a GUI quit and reopen;
    - `wsl --shutdown` gives "Session ended — WSL stopped" with *Restart kernel*, and native surfaces and the daemon are unaffected.
  - **Scenario Q** passes on the same builder:
    - an Explorer drag gives `'C:\src\app\file.txt'` and `'/mnt/c/src/app/file.txt'`;
    - Ctrl+click opens `\\wsl.localhost\…`.
  - **Profiles:** detection on demand uses `wsl.exe --list --verbose` with a timeout and falls back to Lxss.
  - **[added after M3-13's review, F5]** Fallback mode and its reason, and `Lost(WslStopped)`, reach the surface: host protocol `kernel_lost {reason}` and a fallback field in `kernel_hello` (a small contract addition before host 1.3 ships), the engine's `kernel_lost`, `KernelHello.wsl` filled from `Kernel::wsl_identity`. Until then a lost WSL kernel reads as `Ended(Unknown)`; no WSL profile is offered to users before this lands.
  - **[added after M3-11's fix check]** CROP inside WSL: the agent's relayed connections go through `serve_submissions` (its 16-connection limit) and the spawn's `crop_token` and in-distribution endpoint are filled. CROP follow-ups, minor, in the same package:
    - an upload's reservation can be evicted, or capped, once it has been idle well beyond its parts' pace (today a trickled 100 MB upload pins its room);
    - the store's upload give-ups are reported to the book (no OK item with a missing asset);
    - `fit_content` evicts only after the item is known to be added;
    - resumed uploads get their idle time from the host's reconnection, not from load;
    - numbers in exponent form do not grow in the canonical table (`1e15`);
    - `read_json` memory is bounded for many small objects.
  - **[added after M3-13 half 2]** Wire CROP inside WSL with `kernel::offer_wsl_crop(&mut spawn, &endpoint)` (it sets the spawn's token and serves the relay from the same endpoint; keep its guard with the endpoint), set `CONSOLE_CROP_ENDPOINT` (the hello's `crop_endpoint`) and `CONSOLE_CROP_TOKEN` in the kernel's environment, and ship a Linux `console` CLI build into the distribution for `console show`. M-08 through WSL is 24 MiB/s with the agent and 15–17 with the fallback (the `wsl.exe` pipe alone carries 164–265 MiB/s): profile the agent's and the host's per-frame work and state the WSL M-08 result against §1.5.

- **M3-15.** Scenario K passes on the Windows and Linux desktops:
  - one surface shows in two windows, and input from both is serialized exactly once;
  - both windows show identical screens;
  - the size follows the most recent window that typed (checked with `stty size`), and the other window letterboxes;
  - finished output wraps to each window's width;
  - the typing indicator appears, and the window set is restored.

- **M3-16.** Every item on the human's list is done or explicitly deferred with a reason. The known items are done.
  - **[added after M3-03]** A focused live cell has its own accessibility node, so a screen reader does not announce the whole window when a program takes the keyboard; a polite live region for a live cell's new output (§11).

- **M3-17.**
  - `S.md` records, on both platforms:
    - M-06 at p95 ≤ 16.7 ms with no frame over 50 ms (CPU frame time) on 10,000 cells and 1,000,000 lines, flat from 1 k to 10 k cells;
    - M-10 within §10.3 and flat for 20 × 100 MB;
    - M-08 per M3-07, typing in another surface within M-03 × 2 (headless and in the window);
    - IPC bytes per second flat during floods;
    - pruning under budget;
    - fetch latency for distant history.
  - `the_flood_on_a_desktop` passes in the `bench` profile.
  - Baselines for both OSes are saved from one commit.
  - **[added after M3-03]** On the Linux desktop (software Vulkan), typing in another notebook during a flood shows no glyph within 3 s with accessibility off or on; the window uses about 246 s of CPU in a 49 s flood (`docs/progress/m3-linux-p0.md`, Scenario H). Measure the window's frame work under a flood (repaints per output batch, shaping, a frame cap while output streams) and fix the window side; repeat H on a GPU desktop builder to separate rendering cost from the window's own.

- **M3-18.** The table under "Exit evidence" is complete.

### Follow-ups from phase 3 [added 2026-11-23]

One package after M3-05, M3-07 and M3-10 merge (model opus; owned paths: `crates/console-session/src/engine*.rs`, `apps/console-host/src/**`, `apps/consoled/src/{hosts/**, notebook/kernels.rs, lib.rs}`, `crates/console-platform/src/procenv/**`):
- **The live cell during a flood (M3-07):** within twice its idle p95 on both platforms. Host-message decoding and planning move off the daemon's single thread (`consoled/src/lib.rs` `new_current_thread`, `connection.rs` `HostConnection::next`), so a keystroke never waits behind a 64 KiB flood message. M-08 must not fall below its targets.
- **fish (M3-05):** a run takes a steady 1.013 s from submit to its end through the daemon, while it starts within 5 ms: find the timer. After a fallback to Raw, fish's prompt stays blank: the host signals `prompt.fish` to restore its prompt, or the engine accepts fish's carriage return after `B`.
- **`CONSOLE_CHANNEL` (M3-10, M6):** kernels get their channel in the environment, so `console` inside a kernel of a non-stable channel reaches its own daemon without `--channel`.

## Phases and lanes

| Phase (rough days) | Lane A | Lane B | Off lane (no EC2 watcher) | Ends with |
|---|---|---|---|---|
| 0 (day 0) | lead: merge `lead-int6`; Linux M-08 probe | lead: optional bench-profile `the_flood_on_a_desktop` | lead: questions to the human; `remote cost` | M2 closed "not met" with carried items |
| 1 (days 1–3): contract, farm, first notebook features | M3-01 → M3-09 (C-2.0 parts start while M3-01 is in review) | M3-02 (Linux desktop first, WSL builders second) → M3-13 begins (agent and relay tested natively on Linux) | reviews of M3-01 and M3-02; lead bakes in lane gaps | **Trial 5** |
| 2 (days 3–6): Linux joins, daemon features, WSL end to end | M3-08 → M3-11 | M3-13 (WSL builders end to end) → M3-03 | reviews of M3-08 and M3-13; Linux desktop smoke joins the merge gates | **Trial 6** plus Linux screenshots |
| 3 (days 6–8): rich output, runbooks, performance, Linux shells | M3-12 → M3-10 | M3-07 → M3-05 | reviews of M3-11, M3-07 and M3-05 | **Trial 7** |
| 4 (days 8–10.5): WSL in the product, windows, polish, scale | M3-14 → M3-15 | M3-16 → M3-17 | review of M3-17's findings | **Trial 8** (release candidate) |
| 5 (days 10.5–12): exit | M3-18: Windows desktop B, I, J, K and the WSL builder's P, Q | M3-18: Linux desktop B, I, J, K, P0 parity, x86_64 pass, Spike S confirmation | — | M3 exit report, trial at exit |

**Ordering rules:**
- **WSL risk first.** M3-02's WSL acceptance and M3-13 run in phases 1–2.
- **Linux before Linux evidence.** The Linux window (M3-03) runs before any work package needs Linux evidence (M3-15, M3-17).
- **Performance before scale.** M3-07 runs in the same lane right before Spike S.

**File conflicts are avoided by order:**
- The store schema goes to v7 in M3-08, then v8 in M3-11, both in lane A.
- `console-host` is changed by M3-13 (phase 1–2) and M3-11 (phase 2). They touch different files, but the lead merges them in order. M3-07 (phase 3) rebases on both.
- `first_run.rs` and profiles are changed by M3-05 (phase 3), then M3-14 (phase 4).
- `console-ui` is changed by M3-09 (phase 1), M3-03 (phase 2, Linux fixes only), M3-12 and M3-10 (phase 3, one after the other), and M3-15 with M3-16 (phase 4, `root.rs`/`workbench/**` versus `cell/**`/`notebook/**`).

**Flexibility:**
- If the human's list arrives early, M3-16 swaps with M3-05.
- If phase 1 shows WSL needs bare metal, M3-13's end-to-end half waits for the answer while M3-03 moves forward.

## Trial builds (Windows, on the human's PC)

| Trial | Shows |
|---|---|
| 5 (end of phase 1) | Run again in place from keyboard and palette, edit and run, run history, compare two runs, Markdown cells rendered and edited, insert and move cells |
| 6 (end of phase 2) | Pins and bookmarks; workspace clipboard setting; a pwsh kernel's `console show` stored as items (fallback text until trial 7); plus Linux window screenshots and a WSL notebook headless log in the notes |
| 7 (end of phase 3) | Tables, images and Markdown from `console show`; "view as table" for JSON/CSV output; runbooks with Run all; M-08 numbers |
| 8 (end of phase 4) | WSL notebooks (if the PC's WSL works), file drop with the right path syntax, `file://` links, two windows, the human's UI list |

## Exit evidence (per scenario, per platform)

| Scenario | Windows | Linux |
|---|---|---|
| B: Iterate | Desktop driver `-Scenario B` on a fixture crate (`cargo test`, then `cargo test parser`); headless `notebook_features::run_again_keeps_history`; shots `b-1-history`, `b-2-compare` | Same driver checks through AT-SPI; same fixture; same shots |
| I: Runbook | Fixture `.md` with headings, notes and three `pwsh` blocks, the second failing: 0 runs after open (history query); confirmation lists 3; runs 1, 2 and stops; cell 3 has no run; export round trip; `console runbook` CLI | Same, with pwsh from the rebaked image |
| J: Rich result | `console show results.csv` in pwsh: table attached to that run ID, sorted by click and by key, export and find hit the fallback text; invalid and over-1 MB payloads give error items, GUI and daemon alive; foreign and ended tokens refused | Same in bash |
| K: Two windows | Two windows of one GUI (two connections): input from both into one live cell is serialized, each key once; screens identical through UIA; `stty size` follows the last window that typed; letterbox shot; wrap per width | Same on X11 through AT-SPI |
| P: WSL2 | WSL desktop builder (m7i.2xlarge, nested virtualization): detected "Ubuntu (WSL)" profile, verified Full boundaries, WSL tag, `console show results.csv` inside the distribution, survives GUI quit and reopen (same host and agent PIDs), `wsl --shutdown` from a pwsh surface gives "Session ended — WSL stopped" with *Restart kernel*, daemon and native PIDs unchanged | n/a (Windows-specific, §18) |
| Q: Mixed environments | Same builder: root `C:\src\app`, pwsh and WSL bash surfaces; Explorer drag gives `'C:\src\app\file.txt'` and `'/mnt/c/src/app/file.txt'`; Ctrl+click on a `file://` link opens `\\wsl.localhost\Ubuntu\…` | n/a |
| Spike S | c7i.2xlarge exclusive with scratch volume; desktop for M-06: all S criteria; M-08 median ≥ 55 | c7g.4xlarge exclusive; Linux desktop for M-06; M-08 ≥ 50 |
| P0 parity | — (M2 evidence, re-gated) | A, C–H, L, M, O, R, W in the window and headless; F-004 zsh and fish at Full; F-021 systemd unit; F-047 fresh Ubuntu; checklist `m3-linux-p0.md` |
| Extra [added] | — | One linux-x64 pass: A (window), H headless, M-08 |
| Gates | `xtask ci`, `--gpui xtask ci --gui`, desktop A smoke | `xtask ci`, `--gpui xtask ci --gui`, desktop A smoke (X11), A on sway |

## Cost

| Item | Estimate |
|---|---|
| Work packages | About $65–95 (sum of the table) |
| Lead | About $12–15 |
| **Total** | **About $75–110** |

- **Basis:** spot prices from STATUS. Linux c7g at $0.05–0.07 per hour. Windows 6i/7i 2xlarge at about $0.41–0.50 per hour, including the 32 GiB desktop builders. Bakes run on demand at about twice that.
- **Month boundary:** M3 crosses into December.
  - The lead checks `remote cost` at day 0 and at each phase end.
  - If November's month-to-date plus the next phase would pass $120 (80 % of the cap), the heavy runs (M3-07, M3-17, M3-18) wait for 1 December.
- **No surprises:** nested virtualization costs nothing extra. Nothing is planned on GPU, bare-metal or Mac instances unless the human approves.

## Risks

| Risk | Severity | Mitigation |
|---|---|---|
| WSL2 fails under nested virtualization on Windows Server 2025, from a batch logon, or on spot | High | Verified first, in M3-02 (phase 1); desktop logon fallback; bare metal only with approval; P and Q labelled "pending" otherwise |
| GPUI on Linux does not run on lavapipe under Xvfb, or AT-SPI is incomplete | High | M3-02's acceptance opens a window in phase 1; GL/llvmpipe fallback; `vendor/patches/gpui_linux.diff` like ADR-110 |
| GPUI on Linux has IME or key-detail gaps (sides, physical keys) | Medium | Spike I on Linux inside M3-03; minimal patch on the pinned revision |
| Linux arm64 M-08 below 50 (per-core speed) | High | Day-0 probe; host pipelining; question 5 (x64 reference) |
| fish cannot keep the channel from its children | Medium | `begin…end` wrapping (K.md); otherwise §13.6 keeps its row with the human's approval |
| CROP abuse: tokens, sizes, decoders, provenance | Critical | Host-side endpoint with DACL/0700 and a per-session token; daemon re-validation; quotas (§9.5); property-based fuzz tests; independent review |
| Runbooks used to trick users into running commands | High | Atomic import with nothing run; imported markers; confirmation always; review of import and batch code |
| Two EC2 lanes stretch M3 to about 12 working days | Medium | Lanes ordered by risk and dependencies; the lead's runs fill review gaps |
| `console-ui` merge conflicts across six work packages | Medium | Sequential in lane A; disjoint ownership in phase 4 |
| Musl agent cannot be built on Windows with `rust-lld` | Medium | Pure Rust only (rustix, no C); fallback: build on Linux and pass the artifact to Windows runs |
| Explorer drag and link-open hard to automate on a software desktop (Q) | Medium | OLE `DoDragDrop` helper in the driver; check the opened target by window title or a registered test handler |
| The builder's systemd user manager (linger) is not a real desktop session | Medium | Evidence labelled; scope teardown simulated; §6.9 documented |
| M-06 meaningless on software rendering | Medium | In-process CPU frame time, labelled; question 3 (GPU) |
| Windows CLI binary split breaks trials, upgrade survival or Scenario R | Medium | ADR; `builds` and trial packaging updated in M3-10; Scenario R re-run in M3-18 |

## Questions for the human — answered 2026-11-21

1. **UI list:** taken separately later; M3-16 waits for it (lane B swaps M3-16 with M3-05 or later
   work as needed).
2. **WSL2 hardware:** approved — bare metal (about $8–9 an hour, at most 4 hours a day) if nested
   virtualization fails; or a check on the human's PC if its WSL works.
3. **GPU instance:** approved (about 3 hours in total). M3-02 adds a GPU desktop builder option
   (Windows first; NVIDIA g4dn/g5 class, drivers from AWS's driver bucket); M3-17 measures M-02,
   M-03 and M-06 on it once per platform.
4. **Linux desktop:** none (only WSL); Linux evidence is EC2 runs and screenshots.

## Not in M3

- Installers and packages.
- Kitty keyboard and graphics.
- Drag-and-drop docking and presets.
- Kernel manager and notifications.
- Cross-surface search; ephemeral and memory-only modes.
- Reboot restore.
- Prompt rendering.
- The accessibility baseline beyond what the drivers use.
- Settings UI.
- Elevated profiles.
- macOS at runtime.
- The fuzzing campaign.

All of these are M4.

---

## Appendix: what the draft checked in the code, and what it assumed

**Checked in the code and docs (lead-int6 worktree):**

*Notebook features and the contract*
- C-2.0 already has the cell operations, `RunCell`, `MarkdownCell`, `RunOrigin::Runbook` and `CommandCell.draft` (`client.proto:420-484`, `common.proto:376-455`).
- The daemon dispatches and serves them; `run_cell` works on any cell (`apps/consoled/src/notebook/requests.rs:97-102`, `:383-392`).
- The pending contract candidates come from these reports:
  - M2-07: `build`, `build_installed`, `hand_over`;
  - M2-06: `kept`, retention versus clear;
  - M2-02: workbench stream, deleted surfaces' sessions;
  - M2-01: Settle on a setting change.

*GUI and CLI*
- GUI facts:
  - Run again is on headers, while the keyboard and palette reach only the last command;
  - "N earlier runs" is only a label;
  - Markdown is shown as source;
  - there is no link opening or file drop;
  - each window has its own connection;
  - authority is claimed on focus-in;
  - letterboxing exists;
  - Linux key events carry only booleans.
- `console` has no CLI subcommands and no `windows_subsystem` attribute.

*Linux*
- fish profile level versus bootstrap: Prompt level in `first_run.rs` against `UnsupportedShell` in `bootstrap.rs`.
- The systemd-run scope code exists in `spawn/unix.rs`.
- The Linux image package list and musl targets are in `xtask/src/remote/scripts.rs`. The Windows image has no musl targets. The instance candidate families are in `prices.rs`.
- The desktop drivers are Windows-only.
- GPUI uses `gpui_linux`, `gpui_wgpu`, `accesskit_unix` and `atspi` (`Cargo.lock`).
- The Linux flood run `f081` did not include M2-16 (git ancestry).

*WSL and storage*
- `console-wsl` contents; the host refuses WSL launches.
- The store has blobs, `kept` and schema v6.
- M-08 numbers and stage counters are in `bench.md`.

*AWS*
- Nested virtualization on virtual C7i/M7i/R7i and the 8i families, with Hyper-V supported as L1 and WSL2 named as a use case. Source: AWS's documentation (sources below).

**Assumed (not verified):**
- *WSL on our builders*
  - WSL2 works on Windows Server 2025 under nested virtualization from a batch logon (scheduled task) and on spot.
  - m7i is offered in eu-north-1 (c7i is, as the current reference builder).
- *Linux GUI*
  - GPUI renders under Xvfb with Mesa lavapipe or llvmpipe.
  - AT-SPI exposes the tree under a `dbus-run-session`.
- *Builds and code paths*
  - A pure-Rust musl agent links with `rust-lld` on Windows.
  - The daemon's edit-and-run path through drafts behaves as `client.proto` says. I read the dispatch, not its tests.
- *Numbers I have not measured*
  - Windows 7i spot and bare-metal prices.
  - Linux M-08 after M2-16.
  - Work package durations in days and dollar estimates.
- *Local machine:* the human's PC still cannot run WSL (per `COMMON.md`).

**Sources (nested virtualization):**
- [AWS EC2 User Guide: nested virtualization](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html)
- [AWS What's New, Feb 2026](https://aws.amazon.com/about-aws/whats-new/2026/02/amazon-ec2-nested-virtualization-on-virtual)
- [The Register, 2026-02-17](https://www.theregister.com/2026/02/17/nested_virtualization_aws_ec2/)

### Files most critical for the plan

- `C:\Users\phili\github\console\.claude\worktrees\lead-int\crates\console-protocol\proto\console\client\v1\client.proto` (and `common\v1\common.proto`, `host\v1\host.proto`)
- `C:\Users\phili\github\console\.claude\worktrees\lead-int\xtask\src\remote\scripts.rs` (with `prices.rs`, `run.rs`)
- `C:\Users\phili\github\console\.claude\worktrees\lead-int\apps\console-host\src\kernel.rs`
- `C:\Users\phili\github\console\.claude\worktrees\lead-int\crates\console-ui\src\notebook\pane.rs` (with `root.rs`, `lib.rs`)
- `C:\Users\phili\github\console\.claude\worktrees\lead-int\apps\consoled\src\notebook\requests.rs` (with `storage.rs`, `serving.rs`)