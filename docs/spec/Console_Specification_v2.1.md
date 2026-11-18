# Console

## Product & Technical Specification

**Version:** 2.1
**Date:** 18 November 2026
**Status:** Draft for review. Not yet implemented.
**Primary technologies:** Rust, GPUI
**Product category:** Notebook-style development environment for the command line
**Platforms:** Windows (reference platform), Linux, macOS. Sessions may also run inside WSL2 distributions on Windows.

> **Product thesis:** The command line is the most powerful tool developers have, and the worst place to keep work. Console turns it into a **persistent notebook**: every command is a cell with its own output, status, and history; cells live in surfaces that survive restarts and can be arranged, rerun, annotated, shared as runbooks, and extended with rich results and agents. Existing shells and tools run unmodified underneath. Terminal emulation is an engine inside Console, not its user model.

**Conventions.** MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119/RFC 8174. Numbers marked *(tunable)* are starting values to benchmark, not contracts. Each foundational decision is listed in §19 with the spike that validates it and the fallback if it fails.

---

# 1. Product

## 1.1 What Console is, and is not

**Console is:**

- A notebook for the command line: commands are cells, output belongs to its cell, and the notebook is a durable document.
- A workspace for long-running work: shells, servers, watchers, and REPLs keep running when windows close, and are found again where they were left.
- A host for typed content beside command output: notes, tables, images, and later agent activity.
- A front end for the user's own shells (PowerShell, bash, zsh, fish, cmd) and for every program that runs in them.

**Console is not:**

- A terminal emulator with decorations. It uses a terminal emulator internally to run programs correctly; the user works with cells, not with a character grid.
- A new shell or scripting language. The user's shell executes commands; Console never reinterprets shell syntax.
- A Jupyter clone. Console takes the notebook's presentation and workflow, not out-of-order execution against hidden kernel state (§3.6).
- An IDE, an AI product, or a cloud service. Everything works offline, without an account, and without any model provider.

## 1.2 Principles

| ID | Principle | Consequence |
|---|---|---|
| P-01 | The notebook is the user model | The user composes, runs, reads, reruns, and organizes **cells**. Terminal grids appear only while a program is running and needs one. |
| P-02 | Existing tools work unmodified | Every program that works in a terminal works in Console, including full-screen TUIs, REPLs, `ssh`, and password prompts. |
| P-03 | Presentation is not execution | Closing, moving, or rearranging anything in the UI MUST NOT end a process. |
| P-04 | One owner for every piece of state | Each piece of state has exactly one authoritative owner (§2.2). Everything else holds a projection of it. |
| P-05 | Honest history | A cell shows only what Console observed: the exact command it submitted, the output the program produced, the exit status the shell reported. Console never infers or fabricates metadata. |
| P-06 | Immutable once finished | A finished run's output never changes. Everything downstream (sync, caching, search, export) relies on this. |
| P-07 | Performance is a feature | Typing, scrolling, heavy output, long histories, and many sessions stay responsive (§1.5). |
| P-08 | Local-first and private | No account, no network dependency, no telemetry by default. History stays on the machine. |
| P-09 | Standards at the boundaries | PTYs, VT sequences, OSC 7/8/52/133, kitty keyboard and graphics, ACP. Console defines its own protocol only where none fits: its IPC, its kernel protocol, and its rich-output protocol. |
| P-10 | Platform code stays in adapters | OS differences live in adapter crates (§14). Everything above them is platform-neutral. |
| P-11 | Simple before general | Each component does what the current milestone needs, behind a seam that lets it be replaced. No speculative layers. |

## 1.3 Audience and jobs to be done

**Audience:** developers who live on the command line and run several things at once (servers, builds, tests, Git, REPLs); Windows developers who mix PowerShell with Linux toolchains in WSL2; teams that keep operational knowledge in runbooks; later, users of coding agents who need every command an agent runs to be visible and reviewable.

| ID | Job |
|---|---|
| J1 | **Continue where I left off.** Reopen Console and find my notebooks, their history, their layout, and my still-running processes. |
| J2 | **Understand what happened.** See each command with its output, duration, and exit status; find the failing test; collapse the noise; search across everything. |
| J3 | **Iterate.** Edit a command and run it again; compare with the previous run; keep the runs that mattered. |
| J4 | **Use my existing tools.** My shell, my aliases, my profile, `vim`, `ssh`, `htop`, `python`, `git`, compilers, and watchers behave exactly as they do elsewhere. |
| J5 | **Mix Windows and WSL2.** On Windows, a PowerShell notebook and an Ubuntu notebook side by side, with the same features. |
| J6 | **Capture and reuse procedures.** Write notes between commands, save a notebook as a runbook, and run it again later, step by step. |
| J7 | **See richer results.** Tables, images, and formatted text appear as such, with plain text always available. |
| J8 | **Supervise agents** (later). Agents run commands as visible cells, ask before acting, and leave a reviewable record. |

## 1.4 Non-goals for the first public release

- A new shell language, or replacing the user's shell.
- Out-of-order execution with hidden state (Jupyter-style "run cell 3, then cell 1").
- Remote daemons, collaboration, or a browser client. Plain `ssh` inside a cell is in scope.
- A general code editor or Git client.
- Keeping processes alive across a reboot or a WSL VM shutdown. Notebooks, history, and restart intent survive; processes do not.
- Running the Console GUI or daemon inside WSL2. On Windows, Console is a native Windows application; WSL2 is where sessions may run.
- WSL1 as a supported environment.
- A plugin marketplace or an in-process plugin ABI.

## 1.5 Success metrics

Targets are engineering goals to benchmark, not promises. Every result records hardware, OS, display refresh rate, build profile, and dataset. A regression of more than 10% against a stored baseline fails the performance gate for that platform. Metrics marked † are also measured for WSL2 sessions.

| ID | Metric | Initial target | Measurement |
|---|---|---:|---|
| M-01 | Warm launch to an interactive window | p95 < 500 ms | Daemon running, warm caches |
| M-02 | Keystroke to photon in the input editor | p95 ≤ one frame (16.7 ms at 60 Hz) | Local to the GUI; no daemon involved |
| M-03† | Keystroke to photon in a live cell | p95 ≤ 20 ms at 60 Hz; ≤ 12 ms at 120 Hz | Key event timestamp → frame with the echoed character |
| M-04 | Console's own share of M-03 (daemon and session host hops) | p95 ≤ 1 ms | Timestamps at each hop |
| M-05† | Submit to running | p95 ≤ 15 ms | Cell submitted → kernel reports the run started (program time excluded) |
| M-06 | Scroll frame time | p95 ≤ 16.7 ms; no frame > 50 ms | 10,000 cells, 1,000,000 output lines |
| M-07† | Reconnect to a running notebook | p95 < 300 ms | IPC connect → first complete frame |
| M-08† | Output flood | ≥ 50 MB/s sustained; input editor and other surfaces stay within M-02/M-03 × 2 | 1 GB of plain text in one cell while typing in another surface |
| M-09 | Idle CPU | GUI < 1% of one core; daemon and each session host < 0.2%; no timer wakeups above 1 Hz | 10 minutes idle, cursor blink off |
| M-10 | Memory | Within the budgets of §10.3; flat once budgets are reached | 20 sessions, 100 MB+ output each |
| M-11 | Lifecycle correctness | Zero unintended process terminations | Lifecycle suite (§15) |

---

# 2. Concepts and domain model

## 2.1 Vocabulary

| Term | Definition | Persisted |
|---|---|---|
| **Workspace** | A named context: optional root directories, settings, and an ordered list of views. Top level of the sidebar. | Yes |
| **View** | A named, persistent arrangement: a layout tree of panes. Selecting a view never starts a process. | Yes |
| **Pane** | A leaf of a view's layout that shows one surface, with per-placement state (scroll anchor, follow mode, input draft). A pane is not a process. | Yes |
| **Surface** | A persistent object with a stable identity that owns one **document** and binds at most one live **kernel session**. In v1 every surface is a **notebook**. A surface outlives the kernel sessions it binds. | Yes |
| **Document** | The ordered list of cells of a surface. | Yes |
| **Cell** | One unit of a document. Kinds in §2.3. | Yes |
| **Run** | One execution of a command cell: the exact submitted text, the kernel session it ran in, its execution number, start and end time, exit status, working directory, and output. A command cell has zero or more runs. A finished run is immutable. | Yes |
| **Kernel** | The kind of interpreter that executes command cells: a specific shell (PowerShell 7, bash, …) in a specific execution environment, at an integration level (§4.2). | In profiles |
| **Kernel session** | A daemon-managed resource: one running kernel process with its pseudoterminal and its session host. A restarted kernel is a new kernel session. | Metadata; live state until it ends |
| **Execution environment** | Where a kernel session runs: the host OS, or a named WSL2 distribution on a Windows host. Determines path syntax, shell discovery, and signal semantics. | Yes |
| **Launch spec** | What a kernel session was started with: environment, program, arguments, working directory, environment overrides, integration level. | Yes |
| **Profile** | A named, reusable launch spec plus presentation settings. Surfaces are created from profiles. | Yes |
| **Output** | What a run produced: terminal text (logical lines with styles), and typed items (tables, images, text) attached to it. | Per retention |
| **Attachment** | A connected client's live binding to a surface it shows. Recreated on connect. | No |

## 2.2 Ownership (normative)

```text
consoled (per-user daemon; authoritative for everything below)
├── Workspace registry ── Workspace ── View ── layout ── Pane → SurfaceId
├── Surface registry ──── Surface ── Document ── Cells ── Runs ── Output (store)
│                            └── binds 0..1 live Kernel session
├── Kernel manager ────── Kernel session ⇄ Session host process (PTY, emulator, kernel channel)
└── Store (SQLite metadata + append-only output chunks + assets)

console (GPUI app and CLI; one process, many windows)
└── Window → View → Panes ⇄ Attachments (projections only)
```

- The **daemon** owns workspaces, views, layouts, surfaces, documents, cells, runs, and the record of every kernel session. It is the only writer of the store.
- A **session host** owns exactly one kernel session's live machinery: its pseudoterminal, its child processes and their containment, its terminal emulator, and its kernel channel (§6.3). It owns no durable state.
- A **surface** owns its document. Kernel sessions are bound to a surface, never the other way round. Restarting a kernel binds a new kernel session to the same surface and document.
- A **pane** references exactly one surface. A surface MAY appear in several panes, views, and windows at once.
- A surface no pane references is **unplaced**; its kernel session is **detached** and keeps running. Nothing ends because a reference count reached zero.
- **Clients own no state that matters.** Focus, hover, selection, drag state, and caches live in the GUI; everything else is a projection of daemon state.

## 2.3 Cell kinds

| Kind | Purpose | Editable | Executable |
|---|---|---|---|
| `Command` | Command text for the surface's kernel, plus its runs | The text, until the first run; afterwards edits create a new draft for the next run (§3.6) | Yes |
| `Markdown` | Notes, headings, explanations; makes a notebook a runbook | Always | No |
| `Output` | Typed content not tied to a command: background output (§4.7), results submitted for no particular run | No | No |
| `System` | Console's own notices: "Kernel restarted", "Session ended — system restart", "WSL stopped" | No | No |
| `Agent` *(later)* | Agent messages, plans, tool calls, diffs (§11) | No | No |

Typed output (tables, images, formatted text) is attached to a **run** when a running command produced it, and to an `Output` cell otherwise.

## 2.4 Identifiers

All IDs are opaque UUIDv7 values in distinct newtypes: `WorkspaceId`, `ViewId`, `PaneId`, `SurfaceId`, `DocumentId`, `CellId`, `RunId`, `KernelSessionId`, `AssetId`. Names are never keys. Messages between components carry IDs and revision numbers, never labels. A kernel session's ID is never reused.

## 2.5 Illustrative types

```rust
struct Surface { id: SurfaceId, title: String, document: DocumentId,
                 profile: ProfileId, kernel: Option<KernelSessionId>, revision: u64 }

struct Cell { id: CellId, kind: CellKind, revision: u64 }
enum CellKind {
    Command { text: String, runs: Vec<RunId> },
    Markdown { source: String },
    Output { items: Vec<OutputItem> },
    System { notice: SystemNotice },
}

struct Run { id: RunId, cell: CellId, kernel_session: KernelSessionId,
             execution_number: u64,       // per kernel session, from 1
             submitted_text: String,       // exactly what the kernel was given
             origin: RunOrigin,            // User | Runbook | Agent(..)
             cwd_before: Option<EnvPath>, cwd_after: Option<EnvPath>,
             started_at: Timestamp, ended_at: Option<Timestamp>,
             status: RunStatus,            // Queued | Running | Succeeded | Failed(code)
                                           // | Interrupted | Unknown
             output: OutputRef, interactive: bool /* used the alt screen */ }

struct LaunchSpec { env: ExecEnv, program: String, args: Vec<String>,
                    cwd: Option<EnvPath>, env_overrides: Vec<(String, String)>,
                    level: KernelLevel /* Full | Prompt | Raw */ }

enum ExecEnv { Host, Wsl { distro: String } }

/// A path tagged with the environment whose syntax it uses. Never a bare PathBuf
/// across component boundaries (§13.4).
enum EnvPath { Host(PathBuf), Wsl { distro: String, path: String } }
```

These are domain shapes, not a stable API.

---

# 3. The notebook experience

## 3.1 Application shell

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Console   Backend / Development                    ⌕ Command palette      ⋯ │
├───────────────────┬──────────────────────────────────────────────────────────┤
│ WORKSPACES        │ API SERVER  · pwsh · C:\src\api                         │
│ ▾ Backend         │ ┌ [12] cargo run                         ● running 4m │
│   ● Development   │ │   Listening on :3000                                 │
│     Monitoring  ◆ │ └ ...                                                  │
│     Debugging     ├───────────────────────────┬──────────────────────────────┤
│ ▸ Infrastructure  │ TESTS · bash · WSL Ubuntu │ NOTES                        │
│                   │ ┌ [7] cargo test  ✗ 101 3s│ ## Release checklist         │
│ + New workspace   │ │  2 failed ▸             │ ┌ [3] git tag v1.4 ✓ 0.1s    │
│                   │ └                         │ └                            │
│                   │ > ▍                       │ > ▍                          │
├───────────────────┴───────────────────────────┴──────────────────────────────┤
│ Backend   3 kernels running · 1 detached                    Daemon: connected │
└──────────────────────────────────────────────────────────────────────────────┘
```

- The sidebar lists workspaces and their views. Views show activity badges (§3.11). There is no tab bar.
- A view is a split layout of panes; a one-pane view shows no split UI.
- The **kernel manager** (palette and a sidebar section) lists every kernel session, including detached ones.
- Every action is reachable from the command palette, which shows its shortcut. Keymaps follow platform conventions (Cmd on macOS; Ctrl, with Ctrl+Shift where a chord conflicts with a running program, on Windows and Linux).
- Dark, light, and high-contrast themes; reduced motion; zen mode hides all chrome.

## 3.2 Anatomy of a notebook surface

```text
 ## Deploy staging                                   ← Markdown cell
 Run after the release branch is green.

 ┌ [4] cargo build --release        ✓ 0  38.2s  C:\src\api        ← Command cell, latest run
 │   Compiling api v1.4.0                                          ← finished output (document)
 │   Finished `release` profile [optimized] target(s) in 38.19s
 └ ▾ 2 earlier runs

 ┌ [5] ./deploy.ps1 -Env staging    ● running 12s                  ← running cell (live)
 │ Uploading artifacts  ███████████░░░░░░  64%                     ← live terminal region
 └

 ┌ background output  21:04:12                                    ← Output cell
 │ [1]+ Done   sleep 30 && echo done
 └

 PS C:\src\api >  git status▍                                     ← input editor
```

- Cells are shown in document order. Each executed cell shows its **execution number** (`[5]`): the order in which runs happened in the current kernel session (§3.6).
- The **input editor** at the bottom composes the next command. Submitting it appends a command cell and runs it. This is the default flow and feels like a terminal.
- A **running** cell shows a live terminal region (§3.5). A **finished** cell shows its output as a document: final text with styles, in which progress bars and spinners appear in their final state.

## 3.3 The input editor

The input editor is Console's own text editor. It is where commands are composed for Full- and Prompt-level kernels (§4.2). Full-level kernels never involve the shell's line editor; Prompt-level kernels receive the finished text through it.

- Multi-line editing, selection, undo, standard platform text-editing shortcuts, bracket matching, and syntax highlighting per shell (P1).
- **Completion** comes from the kernel (§4.8): commands, arguments, paths, variables, as the user's shell would complete them. Console adds history-based suggestions.
- **History** is Console's own (every run of every surface, searchable, filterable by workspace and directory) and is also added to the shell's own history, so the shell's `history`, `Get-History`, and other terminals see it.
- **Prompt line.** The editor shows a prompt: the current directory and kernel by default. A kernel MAY supply the user's own prompt, evaluated by the shell and sent as styled text (P1), so prompt themes keep working.
- The draft is per pane and persisted with the pane.
- **Submission rules:** Enter submits when the text is complete; Shift+Enter inserts a newline. If the kernel reports the text as incomplete (an open quote, block, or continuation line), Enter inserts a newline instead (P1; v1 MAY rely on Shift+Enter only).
- While a cell is running, the user MAY type and submit in the editor; submitted cells are **queued** and run in order (§3.6).
- The editor never captures keys while a live cell has focus (§3.5).

## 3.4 Command cells and runs

A command cell header shows: execution number, command text (with a visible marker if it came from a runbook or an agent), status, exit code, duration, start time on hover, working directory, and execution environment when it is not the host (for example "WSL · Ubuntu").

Status uses icon, text, and colour, never colour alone:

| Status | Meaning |
|---|---|
| Queued | Waiting for the kernel |
| Running | Started; live |
| Succeeded | Exit status 0 |
| Failed | Non-zero exit status (shown) |
| Interrupted | Ended by the user's interrupt, or by kernel loss |
| Unknown | The kernel cannot report exit status (cmd; Raw level) |

**Cell actions:** run again, edit and run, interrupt, copy command, copy output, copy both, collapse/expand, search within output, pin run, bookmark, export (text, Markdown, JSON), open output in a new surface (P2), delete cell (confirmed if it has runs).

**Large output** collapses automatically beyond 2,000 lines *(tunable)*, showing the head and tail with a "show all" control. Search, copy, and export always see the full output.

## 3.5 Live cells and full-screen programs

While a run is in progress its output region is **live**: a terminal screen at the kernel's terminal size, rendered from the session host's emulator (§5).

- **Focus.** When a cell starts, keyboard focus moves to its live region, so typing reaches the program exactly as in a terminal (passwords, prompts, REPLs, `y/n` questions, Ctrl-C). A shortcut (Escape by default, rebindable; "send Escape to program" is always available) moves focus back to the input editor to compose or queue the next cell. Clicking either moves focus there.
- **Interrupt.** Ctrl-C in a live cell is sent to the program like any key. Ctrl-C in an empty input editor while a cell runs interrupts that cell.
- **Full-screen programs.** When the program switches to the alternate screen (`vim`, `less`, `htop`, `fzf --height=100%`), the cell expands to fill its pane. When it leaves, the cell returns to the document. Intermediate frames are not stored; the run records that it was interactive.
- **REPLs and remote shells.** `python`, `node`, `ssh host` are long-running cells. Their whole interaction happens in the live region; when they exit, the cell finishes with the transcript as its output.
- **Size.** A kernel session's terminal has one size at a time (§7.6). A pane showing a live cell at another size clips or letterboxes it.
- **On finish**, the live region becomes finished output: rows that scrolled off plus the rows still on screen, as logical lines, immutable. Nothing is reformatted or reinterpreted.

## 3.6 Notebook semantics

The kernel is a real shell with real state (current directory, variables, functions, background jobs). Console never pretends otherwise.

- **Execution is sequential per kernel session.** One run at a time; further submissions queue.
- **Execution numbers** count runs per kernel session from 1 and are shown on every run. They make the order of execution visible even when the document's visual order differs.
- **Run again** (in place): the cell gets a new run with a new execution number, executed in the kernel's *current* state. The latest run is shown; earlier runs are kept in the cell's **run history**, one click away, each with its own output.
- **Edit and run:** editing the text of a cell that has runs creates a draft for that cell; running it records a new run with the new text. Every run keeps the exact text it ran.
- **Compare runs** (P1): show two runs of one cell side by side or as a text diff of their output.
- **Insert anywhere:** Markdown and command cells can be inserted anywhere in the document and moved. Moving a cell never changes or re-executes a run.
- **Run all / run from here / run selection** (P1): queue several command cells in document order. Stops at the first run that fails or is interrupted, unless the user chose "continue on failure". Before running more than one cell, Console shows the list of commands for confirmation *(setting: skip the confirmation for the user's own notebooks)*.
- **No hidden replay.** Console never re-executes anything automatically: not on open, not on restore, not on kernel restart (except opt-in auto-restart of the kernel process itself, §10.4).

## 3.7 Runbooks

A runbook is a notebook stored as a portable Markdown file.

- **Export:** Markdown cells as written; command cells as fenced code blocks tagged with the kernel (` ```pwsh `, ` ```bash `); optionally the latest output of each run as a collapsed block.
- **Import / open:** creates a new surface whose command cells have no runs. Nothing runs on open. Cells from an imported file carry an "imported" marker until the user has run or edited them.
- Fenced blocks for a kernel the user has no profile for are imported as Markdown with a notice.
- A runbook is plain Markdown that reads well in any viewer, and can be versioned in Git like any other file.

## 3.8 Output presentation

- Finished output is laid out by the client at its own width; long lines soft-wrap (or scroll horizontally, a per-surface setting) and reflow when the pane is resized.
- Selection works across cells; copy produces plain text by default, styled text on request.
- Links: OSC 8 hyperlinks and detected URLs and paths open only on user action and show their target on hover (§12.2).
- **Rich renderers** (§9): typed output from CROP, and opt-in recognition of whole-run output that is valid JSON, CSV/TSV, or Markdown, offered as an alternative view. The text is always available.
- Search: within a cell, within a surface, and across all surfaces (P1), including output not currently loaded.

## 3.9 Layout and docking

View layouts are split trees whose leaves are panes.

- Operations: split, resize (mouse and keyboard), move a surface to another pane, view, or window, swap, replace, maximize/restore, undo/redo (per view, 100 steps *(tunable)*), apply a layout preset.
- **Drag and drop** (P1): drag a surface from a pane header, the sidebar, or the kernel manager; drop zones (left, right, top, bottom, centre) with a live preview; Escape cancels; every committed change is undoable.
- Layout changes are revisioned transactions on the view; a write carrying a stale revision is rejected and retried once by the client after refresh.
- Panes enforce a minimum of 20 columns × 4 rows *(tunable)*.
- No docking operation starts, suspends, or ends a kernel session. Replacing a pane's surface leaves the former surface intact (possibly unplaced).
- **Layout presets** store a layout shape with named slots. Applying one places the view's existing surfaces in slots; empty slots show "choose or create a surface". Applying a preset never starts a kernel.

## 3.10 Lifecycle actions (the single source of truth)

| Action | Presentation | Processes | Confirmation |
|---|---|---|---|
| **Close pane** | Pane removed | None; the surface may become unplaced, its kernel detached | None; a toast offers *Undo* and *End kernel* |
| **Close view** | View archived for 7 days *(tunable)* | The user chooses per affected kernel | If kernels would be detached: dialog listing them, *Keep running* (default) / *End* / *Cancel*. Kernels also shown in other views are listed separately and never ended by this action |
| **Delete workspace** | Workspace and its views removed | As closing all its views | Same dialog, aggregated |
| **Delete surface** | Surface, document, and history deleted | Its kernel must have ended, or be ended in the same dialog | Always |
| **Interrupt** | Run shows *Interrupted* when it ends | Interrupt to the foreground program (§6.7) | None |
| **End kernel** | Surface shows "Kernel ended"; history kept | Graceful end, then forced after 5 s *(tunable)* per step (§6.7) | If a run is in progress |
| **Restart kernel** | Same surface; `System` cell "Kernel restarted"; execution numbers restart | New kernel session from the launch spec | If a run is in progress |
| **Quit GUI** | Windows close | None | None by default; optional prompt listing running kernels |
| **Clear output** | Deletes output of a run, a cell, a surface, or a workspace | None | For scopes larger than a run |

Invariant: **closing a window, dropping a GPUI entity, losing a client connection, or crashing the GUI MUST NOT end a kernel session or any process.**

## 3.11 Activity and notifications

For surfaces not currently visible:

- Badges on views and in the kernel manager for: new output, bell, run finished (success or failure), input requested (P2), kernel ended.
- Desktop notifications for runs longer than 10 s *(tunable)* that finish out of view, and for program-requested notifications (OSC 9 / OSC 777), rate-limited and switchable per workspace. Native mechanism per platform: Windows toast notifications (registered AppUserModelID), macOS UserNotifications, freedesktop notifications on Linux.
- OSC 9;4 progress appears on the cell header, pane header, and sidebar entry.

---

# 4. Kernels: how commands run

## 4.1 Model

A kernel session is the user's own shell, started by Console with Console's integration loaded, running in a pseudoterminal owned by a session host (§6.3).

- The shell's normal startup runs: the user's rc files and profile load as usual. Integration is added without editing any user file.
- Programs started by a run see a real terminal on standard input, output, and error, so they behave exactly as in any terminal (colour, progress, prompts, TUIs).
- The kernel's state (current directory, variables, functions, aliases, background jobs) persists across runs, exactly as in an interactive shell.
- A surface binds at most one live kernel session. Its runs execute sequentially.

## 4.2 Integration levels

| Level | How a cell is submitted | Boundaries and exit status | Input editor | Used for |
|---|---|---|---|---|
| **Full** | Over the kernel channel (§4.3); the shell's line editor is not involved | Exact, authenticated | Yes, with kernel completion | PowerShell 7, Windows PowerShell 5.1, bash, zsh, fish |
| **Prompt** | Typed into the terminal by Console (bracketed paste when supported, then Enter) | Prompt boundaries from the shell's prompt; exit status only if the shell can report it | Yes, with Console's own completion (paths, history) | cmd.exe; shells where Full fails Spike K |
| **Raw** | Not applicable: the whole kernel session is one live cell | None | No | Any other program used as a kernel (`python`, `ssh host`, a TUI), and integration disabled by the user |

The level is part of the launch spec. If Full integration fails to start (for example, an execution policy blocks it), Console falls back to Prompt or Raw, tells the user once per surface, and never changes the user's policy.

## 4.3 The kernel protocol

Integration consists of a **kernel channel** and **in-band boundary markers**.

**Kernel channel.** A private, bidirectional message channel between the session host and the integration code running inside the shell, created by the session host before the shell starts and passed to it as an inherited handle (an anonymous pipe pair or socketpair; never a named, discoverable endpoint). Its existence is the shell's credential: only the shell process that inherited it can use it. Its handle number may appear in the environment; nothing secret does.

Messages (normative names; encoding fixed in the kernel protocol ADR):

| Direction | Message | Purpose |
|---|---|---|
| host → shell | `init` | Start the integration after the channel is open |
| host → shell | `rebind` | On Windows, after `hello`: ask for fresh non-inheritable channel handles |
| host → shell | `Run { run_id, token, text }` | Execute `text` as the user typed it |
| host → shell | `Complete { req, text, cursor }` | Ask for completions |
| host → shell | `IsComplete { req, text }` | Whether `text` is a complete command (P1) |
| host → shell | `AddHistory { text }` | Add to the shell's own history |
| host → shell | `RenderPrompt { req }` | Evaluate the user's prompt (P1) |
| shell → host | `Hello { pid, shell, version, level, capabilities }` | The integration is running; `pid` is the shell's process ID |
| shell → host | `rebound` | The fresh channel handles are in use (Windows) |
| shell → host | `Ready { cwd, env_delta }` | Idle and waiting for the next `Run` |
| shell → host | `Finished { run_id, exit, cwd, env_delta }` | The run ended (also delivered in-band, see below) |
| shell → host | `Completions`, `Completeness`, `Prompt` | Replies |

**In-band markers.** Output ordering matters: a run's output is exactly the bytes between its start and end, and those bytes travel through the pseudoterminal. So the shell also writes a start marker and an end marker **into its terminal output**: Console-private OSC sequences carrying the `run_id` and a per-run, single-use `token` issued with `Run`. The session host's marker scanner (§5.2) removes them from the stream at their exact byte position. A marker whose token does not match the expected one is not a boundary; it is stripped and logged at debug level. The shell also writes an in-band hello marker when the integration starts, and MAY write an output marker `O` where the run's own output starts; only the first `O` after the start marker counts.

**Threat model.** The kernel channel protects against inheritance and against forged output by programs a run starts: they cannot open it and cannot guess a token. It does not protect against hostile code running as the same user. The user's startup configuration is trusted like the profile.

Standard markers (OSC 133, OSC 7, OSC 9;9) emitted by a shell or a program are used only as described in §4.10; they never create run boundaries for Full-level kernels.

## 4.4 Submitting a cell (Full level)

The integration replaces the shell's interactive read step with a **kernel loop**: instead of drawing a prompt and reading a line from the terminal, the shell waits for the next `Run` on the kernel channel, then executes its text in the shell's global scope, as if the user had typed it, with the terminal as the program's standard streams.

Requirements for every Full-level kernel:

1. The command text is executed with the shell's normal parsing and expansion: aliases, functions, history expansion where the shell does it for typed input, job control, and `exit` behave as if typed.
2. The shell's own prompt and line editor are not drawn or used. The integration MAY evaluate the prompt on request (`RenderPrompt`).
3. Start and end markers enclose exactly the run's execution. The end marker carries the exit status as the shell reports it (`$?`, `$LASTEXITCODE`/`$?` for PowerShell, `$status` for fish).
4. Terminal input left unread when a run ends (type-ahead the program never consumed) is discarded before the next run, the number of discarded bytes is counted in the run's start marker, and it is reported to the user once. It never becomes input to the next run.
5. Interrupting a run (Ctrl-C) ends the run's foreground program and returns the kernel to the loop; the run is `Interrupted`; the host decides this, because the host sent the interrupt.
6. A run that replaces or ends the shell (`exec`, `exit`) ends the kernel session normally.
7. Startup output (from rc files and profiles) before `Hello` goes into a `System` cell "Kernel startup output", collapsed.
8. Nothing secret appears on a command line or in the environment of any process.
9. The bootstrap works under the platform's default security settings (for example PowerShell's default execution policy) without changing them, and is verified against Microsoft Defender before adoption (§12.3).

Each shell's mechanism (how the loop is installed, how the channel handle is opened, how input is drained) is chosen by Spike K and recorded in the kernel ADR. Expected starting points:

| Shell | Loop | Channel |
|---|---|---|
| PowerShell 7 / 5.1 | A bootstrap given with `-NoExit -Command` replaces the interactive host loop with a loop that runs each `Run` as a script block in the global scope | Inherited anonymous pipe handles opened with .NET pipe streams |
| bash | `--rcfile` wrapper that sources the user's rc, then enters a loop reading `Run` messages and executing them in the current shell | Inherited file descriptors |
| zsh | `ZDOTDIR` wrapper chaining to the user's files, same loop | Inherited file descriptors |
| fish | Vendor configuration directory on `XDG_DATA_DIRS`, same loop | Inherited file descriptors |
| cmd.exe | Prompt level only: `PROMPT` carries prompt markers; exit status unknown | None |

If a shell cannot meet the requirements in Spike K, it runs at Prompt level and the gap is listed in §13.6.

## 4.5 Output attribution (normative)

1. Bytes between a run's start and end markers belong to that run, in order. No byte is dropped, reordered, or attributed to another run.
2. Bytes that arrive while no run is in progress (background jobs, timers, a program left running with `&`) go to an `Output` cell labelled "background output", one per burst *(a new cell after 2 s of silence, tunable)*.
3. A run that never receives its end marker (the kernel died, the host was lost) ends as `Interrupted` with exit unknown.
4. Console never derives a command's text, boundaries, or exit status from what is visible on screen.

## 4.6 Input to running programs

- While a cell is live, keys, text, paste, mouse, and focus events from the client go to the session host, which encodes them for the program using the terminal's **current** modes (§5.5) and writes them to the pseudoterminal in arrival order.
- Paste is sanitized (§12.2) and wrapped in bracketed-paste markers when the program enabled them. Newlines in pasted text are sent as CR.
- Several clients MAY send input; it is serialized per kernel session with one monotonic sequence number. A pane shows an indicator when another client typed into the session in the last 10 s *(tunable)*.

## 4.7 Background activity

Background jobs keep running between runs. Their output follows §4.5 rule 2. The kernel manager shows the kernel as busy when a run is in progress, and as idle otherwise; Console does not attempt to track background jobs in v1.

## 4.8 Completion and history

- Full-level kernels answer `Complete` using the shell's own completion system (PowerShell `TabExpansion2`; bash programmable completion; zsh and fish completion functions), so the user's completions keep working. Completions are requested with a deadline of 150 ms *(tunable)*; a late answer is discarded.
- The kernel never runs completion code while a run is in progress; completions then come from Console's history and path completion only.
- Every submitted command is added to Console's history. The kernel adds each run's text to the shell's own history itself; `AddHistory` is for text that is not run.

## 4.9 Trust

- A run's command text is **verified** by construction: Console submitted it.
- Boundaries and exit status of a Full-level run are **verified**: they come from markers carrying that run's single-use token, which only the integration inside the kernel knows.
- Prompt-level boundaries are **unverified**: any program can print a prompt marker. Unverified metadata is shown with a visible label.
- Markers are presentation-only. No marker, token, or OSC sequence can trigger an action, open a file, or change a setting.

## 4.10 Nested shells, SSH, and REPLs

- A program started by a run that is itself a shell (`ssh host`, `wsl` from PowerShell, `bash` inside bash, `python`) is simply the run's foreground program: the cell stays live until it exits.
- OSC 7 and OSC 9;9 working-directory reports inside a live cell update the cell's display only.
- **Remote and nested structure (P2):** if the nested shell emits OSC 133 markers (for example, a remote host with an integration snippet that Console offers to copy), Console MAY show sub-runs inside the live cell, labelled unverified. They never become cells of the surface.

## 4.11 Structured kernels (later)

The kernel protocol is designed so that kernels that produce data, not only text, can be added without changing the document model:

- **PowerShell objects** (P2): the PowerShell kernel MAY return the objects of a run's last pipeline as a typed table output alongside the text it rendered to the terminal.
- **Other kernels** (P2): Python, Nushell, or any interpreter that can implement the kernel channel.

A structured kernel produces the same `Run` records with typed output items (§9). No other part of Console changes.

---

# 5. Terminal emulation

## 5.1 Role

A terminal emulator turns the byte stream that programs write (text interleaved with control sequences for cursor movement, erasing, colour, scroll regions, the alternate screen, input modes, and queries) into a screen of styled cells. Console needs one because the programs it runs write that stream, some of them ask the terminal questions that must be answered (cursor position, device attributes), and Windows' ConPTY itself waits for some answers.

Console confines emulation to one place: **each session host runs exactly one emulator instance for its kernel session.** The daemon and the GUI never parse terminal sequences. What leaves the session host is already structured: live screen state, and finished logical lines with styles.

## 5.2 Pipeline (inside the session host)

```text
pseudoterminal output
   │
   ▼
marker scanner ── kernel markers (run start/end) ──▶ run tracker
   │             ── OSC 7 / 9;9 / 0 / 2 / 8 / 9 / 777 / 52, kitty APC ──▶ handled per §5.6
   ▼
emulator (one per kernel session; primary + alternate screen)
   ├── query replies ──▶ pseudoterminal input (policy in §12.2)
   ├── rows leaving the top of the primary screen ──▶ run output (append-only logical lines)
   └── screen changes ──▶ live screen stream (coalesced)
```

Invariants:

- Bytes are processed strictly in order, and every marker takes effect at its exact byte position.
- Removing a marker never lets the bytes on either side join into a sequence that was not sent.
- Parsing is lossless. When downstream cannot keep up, the host stops reading the pseudoterminal (§6.5); it never drops bytes.

## 5.3 A run's screen

- When a run starts, the primary screen is cleared and the cursor homed. Terminal **modes persist** across runs (bracketed paste, mouse modes, keyboard protocol flags and their stack, character sets, pen), because the program environment is one continuous terminal session.
- Because the shell's prompt is not drawn in the terminal (§4.4), a run's screen holds only that run's output. A program can never overwrite another run's output.
- Rows that scroll off the top are appended to the run's output immediately, as logical lines (soft-wrapped rows joined) with style runs.
- When the run ends, the rows still on screen are appended (trailing blank rows trimmed), and the run's output is sealed.
- Erase-display or clear-scrollback during a run affects only the run's screen; rows already appended to the run's output remain (a "cleared here" marker is recorded). Rows erased by erase-display (ED 2) before they scroll off are not run output; the "cleared here" marker records the erasure.
- Synchronized output (DEC mode 2026) is honoured: screen updates are held until the update ends or 150 ms *(tunable)* pass.

## 5.4 Alternate screen

Entering the alternate screen (DECSET 1049/1047/47) switches the live cell to full-pane presentation, rendered from the emulator's alternate screen at the terminal's size. Frames are never stored. Leaving it returns to the primary screen. The run is marked interactive. A text snapshot of the last frame MAY be kept for accessibility and search *(setting, default off)*.

## 5.5 Modes and key encoding

The session host is the only component that knows the terminal's current modes at the moment input is written, so **key encoding happens in the session host**: legacy encoding, application cursor and keypad modes, modifyOtherKeys, the kitty keyboard protocol (P1), mouse encodings (X10, 1000/1002/1003, SGR 1006), focus events (1004), bracketed paste (2004), and ConPTY's win32-input-mode where the console host requests it. Clients send key events with full information (key, text produced, modifiers with side, AltGr state, repeat, physical key where the platform provides it) and never encode bytes themselves.

## 5.6 Sequences Console handles itself

| Sequence | Handling |
|---|---|
| Kernel markers | Run boundaries (§4.3) |
| OSC 7, OSC 9;9 | Working directory of a live cell, stored as `EnvPath` |
| OSC 0 / 2 | Title of the live cell; sanitized, at most 1,024 characters |
| OSC 8 | Hyperlinks kept as annotations on output text |
| OSC 9, OSC 777, OSC 9;4 | Notifications and progress (§3.11) |
| OSC 52 | Clipboard write per policy; read denied (§12.2) |
| Kitty graphics APC | Images attached to the run (P1, §9.4) |
| Query reports that would echo attacker-controlled text | Not answered (§12.2) |

## 5.7 Emulator library

Console uses **one** existing emulator library behind a `console-terminal` adapter; it does not implement terminal emulation itself. Requirements on the library:

- correct behaviour on the conformance suite (§15) and the compatibility matrix (§15.2);
- grapheme clustering and wide-character handling;
- a way to obtain rows as they leave the screen, with soft-wrap flags and styles;
- control over query replies;
- builds with the project's single build command on Windows (MSVC), Linux, and macOS;
- licence compatible with the allowlist (§14.3).

**Preferred: libghostty-vt** through Console's own thin binding to its C ABI, with the library built by a pinned `cargo xtask` step (no network access during `cargo build`). **Fallback: `alacritty_terminal`**, pinned exactly. Spike V (§19) decides; the result is recorded in an ADR and the other library is not kept in the build.

## 5.8 Windows pseudoconsole

ConPTY is not a byte-transparent channel: its console host keeps its own screen buffer and re-renders it as VT. For native Windows sessions Console MUST:

1. Ship a pinned, side-by-side ConPTY build (`conpty.dll` with its matching console host, from the Windows Terminal project) in its versioned install directory, and load it from there only. The in-box ConPTY is a fallback with documented limitations.
2. Validate in Spike E that kernel markers, OSC 7/9;9/8/52, kitty keyboard and graphics sequences, and DEC 2026 survive the pinned build in order, and record any that do not.
3. Treat ConPTY's own start-up sequences as transport noise that never becomes run output.
4. Run every native Windows session with the console code page set to UTF-8 (65001) for input and output.

---

# 6. Architecture

## 6.1 Processes

| Process | Role | Lifetime |
|---|---|---|
| `console` | GPUI application (any number of windows) and the CLI (`console ls`, `console open`, `console show`, `console runbook`, `console daemon status|stop`) | User-controlled |
| `consoled` | Per-user daemon: registries, documents, store, kernel manager, client sync | Started on demand; exits after 10 min *(tunable)* with no kernel sessions and no clients |
| `console-host` | **Session host**, one per kernel session: pseudoterminal, child process containment, emulator, kernel channel, input encoding, run capture | As long as its kernel session |
| `console-wsl-agent` | Small static Linux binary (x86_64 and aarch64, musl) started inside a WSL2 distribution by a session host; allocates the Linux pseudoterminal and spawns the shell there; relays bytes and the kernel channel | As long as its kernel session |

All processes run as the current user. None ever requires elevation.

## 6.2 Components and data flow

```text
 console (GUI)                         consoled                              console-host (per kernel session)
 ─────────────                         ────────                              ────────────────────────────────
 input editor ── submit cell ─────────▶ document service ── Run ───────────▶ kernel channel ──▶ shell
 live cell ───── key events ──────────▶ kernel manager ──── input ─────────▶ key encoder ──▶ PTY ──▶ program
                                                                                                    │
 document view ◀── cell/run metadata ── document service ◀── run events ──── run tracker ◀── markers │
 output view ◀──── output lines ─────── store (chunks) ◀──── output lines ── emulator ◀── VT bytes ◀┘
 live view ◀────── screen updates ───── live relay ◀──────── screen updates ┘
```

- The **GUI** composes input, renders documents and live screens, and owns focus and selection.
- The **daemon** is the authority for structure and history: it creates cells and runs, persists output, serves documents and output to clients, relays live screens, and supervises session hosts.
- The **session host** is the engine of one kernel session. It turns the pseudoterminal byte stream into run events, output lines, and screen updates, and turns client input events into bytes.

## 6.3 Session hosts

Running each kernel session's engine in its own process gives Console three properties with one mechanism:

- **Survival.** A daemon crash or upgrade does not end any kernel session (§6.8). A session host outlives its daemon and reconnects to the next one.
- **Isolation.** A defect triggered by one program's output (a parser bug, a pathological sequence) affects only that session.
- **Uniformity.** Native sessions and WSL2 sessions are served by the same engine; only the pseudoterminal source differs (§6.10).

Requirements:

- The host is started by the daemon with an explicit launch spec, outside any job object or process group the daemon could be killed with, and detached from any console or controlling terminal.
- It owns the session's containment: a Job Object on Windows (kill-on-close, nested jobs allowed), a new session and process group on POSIX.
- It exposes one private local endpoint for its daemon (named pipe with a user-only DACL and first-instance creation on Windows; a Unix socket in the user's `0700` runtime directory on POSIX), registered in the runtime directory so that a restarted daemon can find it. Peer identity is checked as in §7.1.
- The daemon ↔ host protocol is a subset of the client protocol's messages (§7): run events, output lines, screen updates, input events, resize, interrupt/terminate/kill, exit; plus credit-based flow control in both directions.
- The engine is a library (`console-session`) with a transport seam. If Spike H shows the host process cannot meet M-04 or the memory budget, the same engine runs inside the daemon, and §6.8 survival falls back to "kernel sessions are lost when the daemon crashes".

## 6.4 Daemon internals

- **Registries** for workspaces, views, surfaces, documents, cells, runs, and kernel sessions, each mutated through revisioned transactions applied in one serialized order per document and per workspace.
- **Kernel manager:** starts, supervises, reconnects to, and ends session hosts; holds each kernel session's state machine (§6.6).
- **Document service:** applies cell operations, records runs, and turns host events into document changes.
- **Store:** the only component that touches persistent files (§10).
- **Sync service:** sans-I/O publishers that turn document changes and live screens into per-client messages (§7.4).
- I/O on the daemon runs on an async runtime (Tokio). Work that can block (store writes, fsync) runs off the I/O threads. No lock is held across an await or across I/O.

## 6.5 Backpressure and fairness

- Every queue between pseudoterminal and client is bounded, in bytes.
- When a client cannot keep up, the daemon coalesces **live screen** updates for that client (it sends the latest state of the visible screen, not every intermediate change). Output lines are never coalesced or dropped: they are fetched by the client on demand (§7.4), so a slow client simply fetches later.
- When the daemon cannot keep up with a host, the host's credit runs out, the host stops reading the pseudoterminal, and the kernel's writes block in the OS — standard terminal flow control. Other sessions are unaffected because each has its own host and its own credit.
- The daemon serves hosts fairly (round-robin per batch).
- Derived work (indexing, link detection, renderer recognition) is deferred during sustained output and catches up afterwards; if it is dropped, a diagnostic records it.

## 6.6 Kernel session lifecycle

```text
Starting ──fail──▶ Failed(reason)
   └──Hello──▶ Idle ⇄ Busy(run) ── any number of runs, attach/detach
                 ├── kernel exited ─────────────────▶ Ended(status)
                 ├── end requested ─▶ Ending ───────▶ Ended(status)
                 └── host or PTY lost ──────────────▶ Lost(reason)
Ended | Failed | Lost ── restart ──▶ new kernel session bound to the same surface
```

A Raw-level kernel goes from `Starting` to a single permanent `Busy` run. A restarted kernel always has a new `KernelSessionId`; Console inserts a `System` cell and never presents it as the old session.

## 6.7 Process environment and termination

- **Environment** for a new kernel session:
  - Windows: rebuilt from the registry (system and user `Environment` keys, `PATH` merged) at each start, so a long-running daemon sees changes made by installers.
  - macOS: captured once from a login shell when the daemon starts.
  - Linux: the session/systemd user environment; optionally captured from a login shell *(setting)*.
  - WSL2: the distribution's own login environment, plus only Console's variables.
- Console sets `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=Console`, `TERM_PROGRAM_VERSION`, `CONSOLE_KERNEL_SESSION_ID`, and the CROP variables (§9.1). Capabilities beyond xterm's are discovered through standard queries, which the emulator answers. No `CONSOLE_*` variable is inherited from Console's own environment.
- Termination is exposed to the rest of Console as `interrupt`, `terminate`, and `kill`. The mapping lives in `console-pty`:

| Environment | Containment | Interrupt | Terminate (graceful) | Kill |
|---|---|---|---|---|
| Linux, macOS | Own session and process group | Ctrl-C byte through the PTY | SIGHUP to the process group | SIGKILL to the process group |
| Windows native | ConPTY + one Job Object per session | Ctrl-C through ConPTY | Close the pseudoconsole (`CTRL_CLOSE_EVENT`) | Terminate the Job Object |
| WSL2 | Linux process group, owned by the WSL agent | As Linux | Agent sends SIGHUP | Agent sends SIGKILL |

Each escalation step waits 5 s *(tunable)*. A repository root is never treated as a security boundary.

## 6.8 Daemon lifecycle, upgrades, and survival

**Start and discovery.**

- Exactly one daemon runs per user per release channel (stable, preview, dev each have their own endpoint, lock, and data directory). The GUI, the CLI, or a session host that lost its daemon starts one on demand; a lock (a lock file on POSIX, a named mutex in the user's session namespace including the user's SID hash on Windows) prevents races.
- The daemon is detached from whoever started it:
  - Linux: its own session (`setsid`), started as a transient systemd user unit when systemd is available.
  - macOS: its own session (`setsid`); a LaunchAgent is evaluated before beta.
  - Windows: `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`, never inside a job the GUI or its launcher could close. If breakaway is refused, the GUI starts the daemon through a per-user scheduled task registered by the installer. Console MUST NOT use process-creation techniques commonly associated with malware (for example WMI `Win32_Process.Create`) for this.

**Survival.**

| Event | Kernel sessions | Notebooks and history |
|---|---|---|
| GUI exit or crash | Keep running | Unaffected |
| Daemon crash | Keep running in their hosts; output is held by each host within its credit, then the program blocks until a daemon reconnects; a host that loses its daemon starts a new one (rate-limited) | Up to the last flush (§10.2) |
| Daemon upgrade | Keep running; the new daemon reconnects to existing hosts (it supports the previous host protocol version) | Unaffected |
| Session host crash | That kernel session is `Lost` | Up to the last line the daemon received |
| WSL VM shutdown | WSL kernel sessions are `Lost` | Unaffected |
| Reboot or logout | All kernel sessions end | Restored on next start (§10.4) |

**Version skew and updates.**

- Binaries are installed at versioned paths. An update never replaces or deletes a binary a running process uses; old versions are garbage-collected when unused (this includes the ConPTY pair and the WSL agent copies inside distributions).
- The installer and updater never force-close Console processes.
- The GUI supports the current and the previous protocol major version. A daemon older than that is offered *Keep it running* (its kernel sessions stay reachable through the CLI, and new work goes to a new daemon) or *Restart the engine* (ends its kernel sessions, after confirmation).

## 6.9 Logout

Logging out may end the daemon and all hosts depending on OS policy (Windows always does; Linux depends on logind's `KillUserProcesses`). Console documents this and does not work around it.

## 6.10 WSL2 kernel sessions

On Windows, a surface's kernel MAY run in a WSL2 distribution with every feature and guarantee of a native kernel.

- The session host (a Windows process) starts `console-wsl-agent` inside the distribution with `wsl.exe --distribution <name> --exec <agent path>`, connected through that process's standard streams. The agent allocates a real Linux pseudoterminal, starts the shell with integration (the POSIX mechanism of §4.4), and relays the pseudoterminal and kernel channel bytes to its session host. Programs see a genuine Linux terminal: `SIGWINCH`, process groups, termios.
- Emulation, marker scanning, and input encoding happen in the session host, exactly as for native sessions. The agent does nothing but relay, spawn, resize, and signal; it is small, dependency-light, and has no durable state.
- The agent is copied into a per-user directory in the distribution under a versioned name and verified against a checksum before every start, because the distribution's filesystem is user-writable. It runs as the distribution's default user (or the profile's user), never as root.
- Discovery: installed distributions through `wsl.exe --list --verbose` (with the per-user Lxss registry key as fallback). Each WSL2 distribution becomes a detected profile. The default shell is read from `/etc/passwd` inside the distribution.
- **Fallback:** if the agent cannot be installed or started, the kernel runs `wsl.exe` under ConPTY at Prompt or Raw level, and the surface shows that it is in fallback mode.
- A running agent keeps its distribution alive. `wsl --shutdown`, a VM crash, or a Windows update that restarts WSL makes WSL kernel sessions `Lost`; the daemon and native sessions are unaffected.
- Spike E measures the start-up cost of one agent per kernel session. If it is too high, an agent MAY serve several kernel sessions of one distribution.

---

# 7. Client–daemon protocol

## 7.1 Transport

One abstract local endpoint with a native implementation per platform. Every implementation is user-private, peer-authenticated, ordered, and stream-oriented. The same transport carries daemon ↔ session host traffic.

| Platform | Endpoint | Access control | Peer check |
|---|---|---|---|
| Windows | Named pipe `\\.\pipe\console-<channel>-<user SID hash>`, created with `FILE_FLAG_FIRST_PIPE_INSTANCE`; remote clients rejected | DACL granting only the user's SID (and SYSTEM) | Client process token's user SID compared with the daemon's |
| Linux | Unix domain socket in `$XDG_RUNTIME_DIR/console/` | Directory `0700` | `SO_PEERCRED`; other UIDs rejected |
| macOS | Unix domain socket in a per-user `0700` directory | Directory `0700` | `getpeereid`; other UIDs rejected |
| Session host ↔ WSL agent | Standard streams of the `wsl.exe` process | Inherited handles only; nothing listens | Implicit: the host started the agent |

## 7.2 Framing, encoding, versioning

- Length-prefixed frames carrying Protocol Buffers messages (`prost`). Maximum frame 1 MiB *(tunable)*; stream messages target 64 KiB.
- Handshake: protocol `major.minor`, client kind (gui, cli, crop, host), client version, capabilities; the daemon answers with its version, its channel, and a **daemon instance ID** (random per daemon process; a different value on reconnect means every sequence number the client holds is void).
- Same major means compatible; minor versions only add.
- CROP (§9.1) uses JSON, because its producers are arbitrary programs and its volume is low.

## 7.3 Message families

| Family | Examples |
|---|---|
| Queries | List workspaces, views, surfaces, kernel sessions, profiles; search |
| Workspace and layout operations | Create/rename/delete workspace and view; layout transactions (carry `revision`) |
| Document operations | Insert, move, edit, delete cell; submit run; run again; interrupt; queue operations (carry `revision` where they edit; insert, move, and submit carry none) |
| Kernel operations | Start, restart, end kernel; resize; change size authority |
| Input | Key, text, paste, mouse, and focus events for a live run |
| Subscriptions | Document metadata; live screens; kernel session status; activity |
| Fetches | Output lines of a run by range; assets |
| Streams | Document deltas; live screen updates; activity events |
| Errors | `StaleRevision`, `NotFound`, `PermissionDenied`, `QuotaExceeded`, `Unsupported`, `IncompatibleVersion`, `Busy`, `Internal`; a malformed request is answered `Unsupported` |

## 7.4 Document synchronization

Synchronization is built on three kinds of data with different properties. Each has the simplest mechanism that fits it.

**1. Document metadata: small, ordered, replayable.** Cells, their order, Markdown sources, command texts, runs (status, times, exit, cwd, execution number), and for each run its **output size** (line count, byte count, longest line in cells). A client subscribes to a document and receives a snapshot followed by ordered deltas, each with a per-document sequence number. On reconnect the client sends its last sequence number and receives the deltas since then, or a new snapshot if they are no longer kept. Metadata for 10,000 cells fits a snapshot of a few megabytes, sent in pages.

**2. Output lines: append-only and immutable.** A run's output is a list of logical lines (text plus style runs plus hyperlink annotations), indexed from 0. A line never changes once appended, and a finished run never gains lines. Line indexes count **segments** of at most 16 KiB, so memory stays bounded (§10.3); every segment carries a "continues" flag, and clients join the segments of one logical line for wrapping, copy, and search. Background and startup output are fetched by their cell. Clients **fetch** line ranges they need to display, search, or copy, and may cache them indefinitely under `(run_id, line index)`. Metadata deltas tell clients when a run's line count grew. Lines are never pushed.

**3. Live screens: mutable state, latest wins.** For each live run a client shows, it subscribes to the run's screen: it receives the current screen (rows at terminal width, cursor, the modes needed for rendering, alternate-screen flag), then updates that carry changed rows. A slow client gets coalesced updates. Updates inside a synchronized update are held (§5.3). Unsubscribing or leaving the viewport stops the stream.

Consequences:

- The daemon never lays text out for a client. Finished output is wrapped by each client at its own width (§8.2). Terminal width matters only for live screens, which have exactly one size (§7.6).
- A finished run is transferred at most once per client and cache.
- Viewport-sized IPC: a client subscribes to live screens only for visible live runs and fetches only visible line ranges (plus a margin), so traffic is proportional to what is shown, not to output rate.

## 7.5 Reliability

- Mutating requests carry an operation ID and are idempotent within 5 minutes *(tunable)*, across reconnects.
- Every request gets exactly one answer: a reply or a typed error.
- A request that the daemon has not acknowledged when the connection drops may or may not have been applied; the client repeats it with the same operation ID.
- Closing or losing a connection never ends a kernel session.

## 7.6 Multiple clients and terminal size

- Every client sees the same document and the same live screens.
- A kernel session's terminal has one size. The **size authority** is the most recently focused client that sent keyboard input to that session. Resizes are debounced (50 ms *(tunable)*) and clamped to the minimum pane size.
- Other clients render the live screen at its real size, clipped or letterboxed. Finished output wraps to each client's own width.

---

# 8. GUI

## 8.1 GPUI

GPUI owns windows, focus, keymaps and actions, text shaping and glyph rendering, and GPU scene generation. Console pins one upstream GPUI revision, keeps every GPUI dependency inside `console-ui` and `apps/console`, and upgrades deliberately with smoke tests on every platform. GPUI uses different backends per platform (DirectX 11 with DirectWrite on Windows, Vulkan on Linux, Metal on macOS); each is tested as a separate renderer.

Where the pinned GPUI lacks a capability the specification requires (input method frameworks, key location and AltGr reporting, accessibility live regions), Console carries a minimal patch on its pinned revision, offered upstream, rather than working around the gap elsewhere. Spike I (§19) establishes the list.

## 8.2 Rendering pipeline

```text
document metadata ──▶ document model (per surface) ──▶ height index ──▶ viewport
                                                                          │
output lines (fetched, cached) ──▶ wrap at pane width ──▶ visible rows ◀──┤
live screen updates ─────────────▶ screen grid ─────────▶ visible rows ◀──┘
                                                          │
                                                          ▼
                                                 layout ─▶ glyphs, quads, images ─▶ scene
```

- The **document model** applies metadata deltas and keeps a bounded cache of fetched lines. It is GPUI-free and fully testable without a window (`console-document-view`).
- **Height index:** a sum tree over cells giving O(log n) lookup from scroll offset to cell and row. A cell's height before its lines are fetched is estimated from its line count and longest line; it is corrected after layout. Invalidation is keyed by (cell revision, width, font metrics).
- **Wrapping** uses one Unicode width and grapheme function shared with the emulator adapter (`console-text`), so wrapped finished output and live screens agree on cell widths.
- **Virtualization:** only visible cells, and only visible rows within large cells, are laid out and rendered.
- **Follow mode** per pane: the pane follows new output until the user scrolls up; scrolling to the end, or submitting a cell, re-enables it.
- Output updates are batched per frame. A typed character appears by the next frame.
- Glyph shaping, cluster measurement, and text runs are cached. Image decoding runs off the UI thread. GPU textures have a budget of 256 MB *(tunable)*, evicted least-recently-used.
- Fonts: ligatures configurable (off by default in output and live regions); fallback chain for symbols and emoji; cell-grid alignment for live screens; proportional fonts allowed in Markdown and rich output. Defaults come from fonts that ship with each OS.
- DPI: per-monitor DPI awareness on Windows, Retina scale on macOS, fractional scaling on Wayland; moving a window between monitors re-lays out without a visible glitch.

## 8.3 Input routing

Priority order:

1. Modal dialogs and overlays.
2. App-reserved bindings (a small default set, all rebindable), except while **passthrough** is active for a live cell.
3. The focused element: the input editor, a cell's controls, or a live cell.
4. In a live cell: everything not reserved is sent as input events to the session host (§5.5).

A palette action "Send next key to program" covers reserved keys. Escape in a live cell is reserved only for "return to input editor" *(rebindable)*; double-Escape or the palette action sends Escape to the program *(tunable)*.

## 8.4 Text input requirements

The input editor and live cells both need full-quality text input on every platform:

- IME composition through the platform's input method framework (on Windows the system's IME interfaces, IMM32 or TSF; macOS input sources; IBus/Fcitx through the text-input protocol on Wayland, XIM on X11), with composition and candidates at the caret and reconversion where the platform offers it.
- Dead keys and AltGr as character-producing modifiers on layouts that use them.
- Option-as-Meta configurable per side on macOS.
- Clipboard: native on each platform; on Linux both CLIPBOARD and PRIMARY (middle-click paste from PRIMARY on by default on Linux).

## 8.5 Accessibility

The notebook model is an accessibility advantage: every command is a discrete, labelled node.

- Accessibility tree through AccessKit (UI Automation on Windows, NSAccessibility on macOS, AT-SPI on Linux), with equal screen-reader quality required for Narrator and NVDA, VoiceOver, and Orca.
- Exposed: sidebar tree, views, panes, cells (role, label with command text, status, exit code, duration), output text, and the input editor as an editable text field.
- A live cell's new output is announced politely and rate-limited; the alternate screen exposes the current screen text.
- Everything works from the keyboard, in a logical focus order (sidebar → pane header → cells → input editor).
- Text scaling, high-contrast themes, reduced motion, no colour-only status.

---

# 9. Rich content

## 9.1 Console Rich Output Protocol (CROP)

CROP lets a local program attach typed results to the run it belongs to.

- **Transport:** each kernel session's environment contains `CONSOLE_CROP_ENDPOINT` (opaque: a named pipe on Windows, a Unix socket on POSIX, a socket inside the distribution served by the WSL agent for WSL2) and `CONSOLE_CROP_TOKEN`, a random capability scoped to that kernel session and invalidated when it ends. These variables are not forwarded over SSH by default, so CROP is local by construction.
- **Messages** are JSON, at most 1 MB; larger binaries are uploaded as assets by reference (at most 100 MB *(tunable)*).
- **Target:** the kernel session's current run, or an `Output` cell if no run is in progress.
- `fallback_text` is required and used for search, export, accessibility, and clients that cannot render the kind.
- Unknown kinds or versions render as an error item showing the fallback text; they never crash a client.
- Producers submit data; Console chooses a trusted renderer. No producer can supply UI code.
- Every item records its provenance (kernel session, run, producer PID when available).

```json
{
  "crop": 1,
  "kind": "console.table",
  "schema_version": 1,
  "fallback_text": "parse 12.4\nrender 8.1",
  "payload": {
    "columns": [{"name": "name", "type": "string"}, {"name": "duration_ms", "type": "number"}],
    "rows": [["parse", 12.4], ["render", 8.1]]
  }
}
```

v1 kinds: `console.table`, `console.image`, `console.markdown`, `console.text`. Later: charts, diffs, file previews.

## 9.2 `console show`

The reference producer: `console show <file|->` renders images, CSV/TSV/JSON as tables, and Markdown, through CROP. Outside Console it prints text. Inside WSL2 it is available as a Linux binary.

## 9.3 Recognized output

When a finished run's entire output is valid JSON, CSV/TSV, or Markdown and within 10 MB *(tunable)*, the cell offers an alternative rendered view (P1). Recognition is local, presentation-only, and never changes the stored output.

## 9.4 Kitty graphics (P1)

- Direct (inline) transmission is supported. File-based and shared-memory transmission are accepted only from local kernel sessions, only for files the user can read, and never when the stream comes from a nested remote session.
- WSL2 kernels count as local for file-based transmission; the agent reads the file inside the distribution and forwards the decoded data. Shared memory is rejected for WSL2.
- Images belong to the run that was live when they arrived and scroll with its output. Placements on the alternate screen are discarded when it ends.

## 9.5 Limits

All terminal-originated and CROP content is untrusted. Images decode under quotas (at most 50 megapixels and 100 MB decoded per image; 256 MB per kernel session *(tunable)*); decoders are fuzzed; decoding runs off the UI thread and the daemon's I/O threads.

---

# 10. Persistence and storage

## 10.1 Storage classes

| Class | Contents | Form | Retention |
|---|---|---|---|
| Metadata | Workspaces, views, layouts, panes, surfaces, documents, cells, runs, kernel session records, profiles, permissions | SQLite (WAL) | Durable |
| Output | Run output lines | Append-only chunk files per run, plus a line index | Budgets (§10.3) |
| Assets | Images, CROP binaries | Content-addressed files | Quota + LRU; pinned items kept |
| Search index | Commands, output tokens, Markdown | Rebuildable files | May be deleted at any time |
| Live state | Pseudoterminals, processes, emulator state | Session host memory | Kernel session lifetime |
| Diagnostics | Bounded logs, metrics | Log directory | 7 days / 50 MB *(tunable)* |

**Platform locations:**

| | Windows | macOS | Linux |
|---|---|---|---|
| Config | `%APPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_CONFIG_HOME/console/` |
| Data | `%LOCALAPPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_DATA_HOME/console/` |
| Logs | `%LOCALAPPDATA%\Console\logs\` | `~/Library/Logs/Console/` | `$XDG_STATE_HOME/console/` |
| Runtime | Named objects (§7.1, §6.8) | Per-user `0700` directory | `$XDG_RUNTIME_DIR/console/` |

Dev builds use their own channel, endpoints, and data directory, and never touch an installed Console's data.

## 10.2 Write model

- Output lines are appended to the run's current chunk as the session host delivers them, and flushed every 1 s or 256 KB *(tunable)*, whichever comes first. The daemon acknowledges lines to the host only after they are flushed; the host keeps unacknowledged lines within its credit (§6.8).
- A chunk file is published atomically (write to a temporary file, flush, rename; on Windows the chunk is flushed, renamed with `SetFileInformationByHandle(FileRenameInfoEx)` using replace and POSIX semantics through the same handle, and flushed again, falling back to `FileRenameInfo` with replace-if-exists, so a scanner holding the old file cannot fail a publish; on Linux also `fsync` the directory) **before** the metadata row that references it is committed. Metadata never points to a missing chunk; orphaned chunks are collected at startup.
- Metadata changes are transactions with a schema version and revisions.
- On Windows, store operations retry sharing violations caused by antivirus, indexers, and backup agents with bounded backoff. Performance gates run with Microsoft Defender real-time protection on.
- Schema migrations back up the database first, run in one transaction, and are tested forward from every released schema. Downgrade means restoring the backup.

## 10.3 Memory model and budgets *(all tunable)*

| Where | Budget |
|---|---|
| Session host | Emulator state for one terminal, plus unacknowledged output lines up to 8 MB; beyond that it stops reading the pseudoterminal |
| Daemon, per kernel session | Tail of the current run's lines not yet flushed, up to 1 MB; no other output is held in memory beyond a shared LRU cache |
| Daemon, shared cache | Recently read output chunks, 64 MB |
| GUI, per window | Fetched lines cache 64 MB; GPU textures 256 MB |
| Disk, per surface | 500 MB of output; oldest runs' output pruned first |
| Disk, total | 4 GB; oldest surfaces' output pruned first |

- Pinned and bookmarked runs are kept within the quota and pruned last.
- A pruned run keeps its metadata (command, status, times) and shows "output removed by retention".
- No single run can exhaust memory: a run that prints 100 GB is limited by disk budgets, and its oldest lines are pruned while it runs (the cell shows "earlier output removed").
- Binary or pathological output never causes unbounded allocation; invalid UTF-8 is replaced at decode time.

## 10.4 Restore

- **GUI reconnect:** the GUI shows the last layout immediately from its own cache, then reconciles with the daemon (M-07).
- **Daemon restart with hosts alive:** the new daemon reads the store, finds registered session hosts, and reconnects; nothing is lost beyond unflushed output, which the hosts resend.
- **Reboot, daemon loss without hosts, WSL shutdown:** workspaces, views, layouts, documents, and output up to the last flush are restored. Each surface whose kernel session no longer exists shows a `System` cell: "Session ended — system restart" (or "— engine stopped", "— WSL stopped") with *Restart kernel*.
- *Restart kernel* starts a new kernel session from the launch spec in the last reported working directory and the same execution environment. If a WSL distribution no longer exists, Console says so and offers another profile.
- **Auto-restart** of a kernel is opt-in per surface and never the default. It starts the shell only; it never re-runs a cell.

## 10.5 Privacy, retention, and search

- History persists to disk by default within budgets, because J1 needs it. Users can choose memory-only per workspace and **ephemeral** per surface (nothing written to disk, nothing indexed).
- Retention by size and age; explicit clear actions (§3.10).
- Deleting output removes it from the search index in the same operation. Search never returns deleted or ephemeral content.
- Data files are created with user-only permissions. Encryption at rest beyond OS disk encryption is P2. Console never describes a user-permission file as encrypted.
- Telemetry and crash reporting are off by default and opt-in; output and file contents are never uploaded.

## 10.6 Configuration and profiles

- Global settings in one TOML file in the config directory, hot-reloaded; invalid configuration never prevents startup (the last valid values are used and the error is shown). The settings UI edits the same file and preserves comments where practical.
- Platform-specific values use explicit sections (`[platform.windows]`), so one file works everywhere.
- Workspace settings are stored in the metadata database and can be exported and imported as TOML.
- Keymaps are a separate TOML file using action names.
- **Profiles** are auto-detected on first run and on demand. Windows: PowerShell 7, Windows PowerShell 5.1, cmd, Git Bash, MSYS2, and each WSL2 distribution. Linux and macOS: the login shell plus installed bash, zsh, fish, and pwsh. The default profile is the login shell on Linux and macOS, and PowerShell 7 (else Windows PowerShell) on Windows; any profile can be made the default.

---

# 11. Agents (later)

Console is fully functional without any model provider. Agent support comes after the core product (milestone M5) and fits the notebook model directly.

- Console is an **Agent Client Protocol (ACP) client**. An agent runs as a subprocess speaking ACP over standard streams; any ACP agent can be used. Claude is used through its community-maintained ACP adapter. Console does not invent an agent protocol, and extends ACP only through its extension mechanism.
- An agent conversation is a surface (or a section of one) whose document holds `Agent` cells: messages, plans, tool calls, permission requests, and diffs.
- **Commands an agent runs are command cells** in a visible kernel session, with `origin = Agent` and the agent's identity on the header. ACP's `terminal/*` methods map onto creating such cells and reading their runs. Agents never get hidden shells.
- `session/request_permission` goes to Console's permission broker: policy per workspace (*ask* by default; *allow for this run*; *always allow this tool in this workspace*), with an approval UI and an audit log.
- File writes (`fs/write_text_file`) show a diff and require approval when policy says so.
- Agents have an execution environment like kernels: on Windows an agent may run natively or inside WSL2, and the paths it uses are interpreted and shown in that environment.
- Credentials live in OS secret storage and are passed only to the agent process that needs them, never to kernels.
- Swapping agents never changes the surface, document, or cell schemas.

---

# 12. Security

## 12.1 Trust zones

| Zone | Trust | Notes |
|---|---|---|
| GUI user actions | Trusted (user intent) | |
| Daemon, session hosts, IPC | Trusted local services | Same-user peers only (§7.1) |
| WSL agent | Trusted relay in a user-writable environment | Checksum-verified before every start; what it reports from the distribution is untrusted, like terminal output |
| Kernel channel messages | Authenticated by possession of the inherited channel | Used for structure, completion, and history only |
| Terminal output | **Untrusted**, even when local | Any program can emit any bytes |
| Prompt-level and nested markers | Unverified, presentation-only | |
| CROP producers | Capability-scoped by session token | Local only |
| Imported runbooks | Untrusted content | Never executed without user action (§3.7) |
| Agents | Untrusted executors behind the permission broker | |
| Remote hosts | Untrusted streams | No file-based graphics, no CROP |

## 12.2 Required defenses

- **No echo-back:** title reporting (CSI 20t/21t) is disabled; Console never answers a query by reflecting text a program set (titles, colours it set, DECRQSS of attacker-controlled state).
- **Clipboard:** OSC 52 write requires the per-workspace setting *(default: ask once per kernel session)*; OSC 52 read is denied.
- **Paste:** ESC sequences matching the bracketed-paste end marker are removed from pasted text; other C0/C1 controls except tab and newline are removed *(setting)*. Console warns before pasting multi-line text into a live cell without bracketed paste *(setting)*.
- **Links:** open only on user action, with the target shown on hover; `http`, `https`, `mailto`, and `file` (local kernels) open without confirmation; everything else asks.
- **Markdown rendering:** no raw HTML, no script, no remote images unless the user allows them per surface.
- **Runbooks:** never auto-run; "run all" shows the commands first (§3.6); imported cells are marked.
- **Limits:** marker payloads 4 KiB, titles 1,024 characters, OSC strings 1 MiB, CROP messages 1 MB, images per §9.5; all parsers of untrusted input are fuzzed.
- No terminal sequence can open a file, run a command, or invoke a UI action.
- **IPC:** peer identity check, user-only access control, first-instance creation, typed validation of every message.
- **Windows DLL loading:** ConPTY and every other DLL load from the install directory or System32 only (`SetDefaultDllDirectories`).
- **Logs and crash reports:** never contain output, command text, or secrets at info level or above; known token formats are redacted.
- **Supply chain:** `cargo deny` (licences, advisories, sources), pinned GPUI and ConPTY, reproducible release builds, signed binaries (Authenticode; Developer ID and notarization; signed Linux packages), signed updates.

## 12.3 Security software

Console MUST NOT adapt its behaviour to evade antivirus or endpoint-protection products. If security software refuses a Console launch mechanism, that mechanism is redesigned openly; it is never tuned until it passes. New launch mechanisms (kernel bootstraps, daemon detachment) are run under Microsoft Defender's default configuration before adoption.

## 12.4 Elevation

Console never runs elevated, and elevated processes never attach to a non-elevated daemon. A profile MAY be marked "Run as administrator" (Windows, P1): it runs in a separate elevated daemon with its own endpoint and store, visibly distinct, sharing no history.

**Default:** a feature that cannot establish a safe trust boundary stays disabled until it can.

---

# 13. Platforms

## 13.1 Platform policy (normative)

1. **Windows is the reference platform.** It is the primary development host, gets every feature first, and its gates run on every change.
2. **Platform phases.** Linux joins the runtime gates no later than the exit of M3, and macOS no later than the exit of M4 (public beta). From its phase on, a platform has the same feature set and the same gates as Windows, and a milestone exits only when its criteria pass on every platform in phase.
3. **Code is platform-neutral from the start.** Every crate builds for Windows, Linux, and macOS targets in every change, and platform-specific code is confined to the adapter crates (`console-platform`, `console-pty`, the WSL agent) and GPUI. `#[cfg(windows)]` / `#[cfg(unix)]` elsewhere fails review unless an ADR allows it.
4. **Nothing is "Windows-only" by accident.** A platform may have a different *mechanism* (§7.1, §6.7, §10.1), never a missing feature, unless it is listed in §13.6 with a reason.
5. **Shells are not tied to platforms.** Any shell runs on any platform where it exists (pwsh on Linux, bash on Windows through Git Bash, MSYS2, or WSL2). Integration is per shell, not per OS.
6. **Evidence is labelled honestly.** Until a platform is in phase, its status in progress reports reads "compiles" or "pending", never "verified".

## 13.2 Support matrix

| Platform | Pseudoterminal | IPC | GUI backend | Phase |
|---|---|---|---|---|
| Windows 10 22H2+ / Windows 11 (x64, ARM64) | Pinned side-by-side ConPTY; Job Objects | Named pipes | GPUI / DirectX 11 + DirectWrite | From M0 |
| WSL2 on a supported Windows host | Linux PTY through the WSL agent | Agent's standard streams | Windows GUI | From M3 |
| Linux (x64, ARM64; glibc) | POSIX PTY; process groups; systemd user units | Unix sockets | GPUI / Vulkan; Wayland and X11 | By M3 exit |
| macOS 13+ (Apple silicon, x64) | POSIX PTY; process groups | Unix sockets | GPUI / Metal | By M4 exit |
| Remote hosts over SSH | `ssh` in a live cell | — | — | From M1 |

Minimum OS versions are confirmed against GPUI's and ConPTY's requirements in M0.

## 13.3 Windows specifics

- **Pseudoconsole:** pinned side-by-side ConPTY build (§5.8); in-box ConPTY as a documented fallback.
- **Containment:** one Job Object per kernel session, created by its session host; the daemon and hosts outside any closable job (§6.8).
- **Legacy console programs** that use the console API instead of VT run through ConPTY's translation; programs that read the console buffer directly are a known compatibility class, tested in §15.2.
- **Encoding:** UTF-8 code page in every session (§5.8). Programs that force a legacy code page are a tested compatibility case.
- **GUI and CLI binaries:** the GUI is a Windows-subsystem binary; the CLI entry point is a console-subsystem binary (or attaches to its parent console), so `console ls` prints to the invoking terminal.
- **Signing:** Authenticode; SmartScreen reputation is part of release readiness.

## 13.4 Paths and execution environments

Windows paths and WSL2 paths meet in Console, and confusing them causes wrong-file actions.

- Paths crossing component boundaries are `EnvPath` (§2.5), never strings. Windows paths compare case-insensitively, POSIX paths case-sensitively.
- **Translation** happens only at explicit, user-visible boundaries: opening a link, dropping a file onto a surface, applying a workspace root to a kernel in another environment, "open new surface here". Windows → WSL2 uses the `/mnt/<drive>/…` mapping (or the distribution's configured automount root); WSL2 → Windows uses `\\wsl.localhost\<distro>\…`. Translation runs inside the distribution (through the agent, using `wslpath` rules), never by string rewriting in the GUI.
- OSC 7 and OSC 8 `file://` URIs from WSL2 kernels are resolved inside that distribution.
- Dropping a file onto a surface inserts the path in the **target kernel's** syntax, quoted for its shell, into the input editor (or the live cell, if focused).
- A workspace root may be a Windows path or a WSL2 path; new surfaces default to the environment of the root they are created from. Console shows a one-time hint when a root and its kernels are in different environments (cross-VM file access is slow) and never moves files.
- The store always lives on the host filesystem, never inside a distribution or on `\\wsl.localhost`.
- Paths in the store are long-path safe on Windows (long-path-aware manifest; `\\?\` prefixes where APIs need them).

## 13.5 Development environment (normative for contributors)

- The codebase builds, tests, and debugs **natively** on Windows (MSVC) without WSL2, MSYS2, or Git Bash, and natively on Linux and macOS.
- **One entry point:** `cargo build` and `cargo test` work with the Rust toolchain plus each platform's standard native toolchain. Everything else (code generation, the emulator library build, the ConPTY download, packaging, CI helpers, the WSL agent cross-build) is a `cargo xtask` subcommand written in Rust. A single `cargo xtask bootstrap` installs pinned extra tools. Scripts in other languages are at most thin wrappers around `cargo xtask`.
- **Targets:** `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`; `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` for the WSL agent.
- **Repository hygiene:** `.gitattributes` fixes line endings (`* text=auto eol=lf`; shell scripts and byte-exact fixtures `eol=lf`; files that need CRLF marked explicitly). No symlinks, no names differing only in case, no Windows-reserved names, paths short enough for default Windows settings. CI enforces all of it.
- **Tests are platform-neutral by default.** Tests that need a specific shell, PowerShell version, or WSL2 declare it and are *skipped with a visible reason* when it is missing; `cargo xtask test --all-envs` on a provisioned machine runs everything.
- **Debugging:** `consoled --foreground --channel dev` and `console-host --foreground` run under a debugger on any OS.
- **CI:** every change runs build, lint, unit, integration, and pseudoterminal tests on Windows and, from their phase on (§13.1), Linux and macOS; plus compile checks for every target on every change; plus WSL2 integration tests on a Windows runner with WSL2 (self-hosted if hosted runners lack nested virtualization).

## 13.6 Accepted platform differences

| Area | Difference | Reason |
|---|---|---|
| Logout | Windows sign-out always ends kernel sessions; Linux depends on logind policy | OS policy (§6.9) |
| cmd.exe | Prompt level only; exit status unknown | cmd cannot run a kernel loop or report the previous exit status |
| Native Windows fidelity | Sequences that do not survive the pinned ConPTY are listed as limitations | ConPTY re-renders its own buffer (§5.8) |
| WSL2 lifetime | WSL2 kernel sessions end with the WSL VM | Windows controls the VM |
| PRIMARY selection | Middle-click paste only on Linux | Platform convention |
| Git Bash and other MSYS2/Cygwin shells on Windows | Prompt level | MSYS2 cannot open inherited handles and its only IPC is named pipes (§4.3) |
| fish | Full level pending | Programs fish starts inherit the kernel channel |

Every other difference is a defect.

---

# 14. Rust workspace and module boundaries

## 14.1 Crates

Start with fewer crates when that is simpler; what matters is the dependency direction, enforced in CI (a crate-graph check plus `cargo deny` bans).

```text
console/
├── apps/
│   ├── console/              # GPUI app + CLI
│   ├── consoled/             # daemon
│   ├── console-host/         # session host (one per kernel session)
│   └── console-wsl-agent/    # Linux musl binary; WSL2 pseudoterminal relay
├── crates/
│   ├── console-domain/       # IDs, entities, document and run model, invariants, EnvPath (no I/O)
│   ├── console-protocol/     # protobuf schemas (client, host), framing, handshake, versions (no I/O)
│   ├── console-text/         # Unicode width and grapheme rules shared by emulator adapter and GUI
│   ├── console-platform/     # OS adapters: dirs, local endpoints, process start and detach,
│   │                         #   environment capture, notifications, file semantics, profiles
│   ├── console-pty/          # POSIX PTY, ConPTY, containment, interrupt/terminate/kill
│   ├── console-terminal/     # emulator adapter, marker scanner, key encoder
│   ├── console-kernel/       # integration scripts per shell, kernel channel messages, bootstrap plans
│   ├── console-session/      # session engine: PTY + emulator + kernel channel + run capture (sans transport)
│   ├── console-store/        # SQLite metadata, output chunks, assets, search index
│   ├── console-sync/         # sans-I/O publishers: document deltas, line fetches, live screens
│   ├── console-client/       # client library for GUI, CLI, tests
│   ├── console-document-view/# GUI-side document model, height index, viewport (no GPUI)
│   ├── console-ui/           # GPUI views: shell, sidebar, layout, notebook, input editor, live cells
│   └── console-crop/         # CROP server and validation; later: ACP client
├── xtask/
├── integration-tests/  benchmarks/  fuzz/  fixtures/
└── docs/ (spec/, decisions/, protocols/)
```

## 14.2 Dependency rules

```text
console-domain ← console-protocol ← console-text
      ↑
platform · pty · terminal · kernel · session · store · sync · crop      (no GPUI)
      ↑
apps/consoled (domain, protocol, platform, store, sync, crop, client-side of host protocol)
apps/console-host (domain, protocol, platform, pty, terminal, kernel, session)
apps/console-wsl-agent (protocol subset, pty (unix), kernel scripts) — small, no emulator

console-client → protocol, platform
console-document-view → domain, protocol, text
console-ui → console-client, console-document-view, text, gpui     (no PTY, no emulator)
```

- `console-domain` and `console-protocol` have no I/O and no GPUI.
- Only `console-ui` and `apps/console` depend on GPUI.
- Only `console-terminal` depends on the emulator library, and no library type appears in its public API.
- The daemon never depends on `console-terminal` or `console-pty`: it does not parse terminal output or own pseudoterminals.
- `console-wsl-agent` stays small: it is copied into user distributions and must start fast.

## 14.3 Engineering standards

- Rust edition 2024; toolchain pinned in `rust-toolchain.toml`.
- `unsafe_op_in_unsafe_fn` denied; every `unsafe` block has a `// SAFETY:` comment; the `windows` crate is preferred over hand-written FFI.
- `thiserror` in libraries; `anyhow` only in binaries and tests. No `unwrap`/`expect` on paths reachable from untrusted input or in long-running processes, except on proven invariants with a comment.
- `tracing` with structured fields. Output, command text, and secrets are never logged at info level or above.
- Cores are sans-I/O where practical (session engine, sync publishers, document view, codec) so they can be tested deterministically.
- Documentation states behaviour and invariants and cites spec sections. It does not narrate how or when the code was written.
- Licences pass `cargo deny` against an allowlist; no GPL or AGPL dependencies. Console's own licence is MIT OR Apache-2.0 (§21). The bundled ConPTY build (MIT) ships with its notice.

---

# 15. Testing and quality

## 15.1 Test layers

- **Domain:** layout invariants, ownership and lifecycle rules (§2.2, §3.10), run and execution-number rules (§3.6), migrations.
- **Property-based:** layout tree normalization and undo/redo; document operations; output attribution under random interleavings of markers, output, and chunk boundaries (§4.5); sync convergence (a model client against the publishers, with reconnects, slow clients, and pruning).
- **Fuzzing:** marker scanner, emulator adapter input, kernel channel messages, CROP JSON, protobuf frames, kitty graphics, Markdown renderer. Continuous, with a time-boxed run in CI.
- **Emulator conformance:** a suite of VT behaviours with expected screens, run against the adapter, plus external suites (vttest, esctest where applicable). Results are recorded per library version.
- **Kernel contract tests:** for each shell and level, the same suite: submission semantics, aliases and functions, `cd` and environment persistence, exit statuses, interrupt, type-ahead discard, `exit`/`exec`, startup output, completion, history, background output, multi-line commands.
- **Session host and multiplexer:** attach/detach, simultaneous input, GUI hard kill, daemon crash and restart with live hosts, host crash, version skew, flood fairness (M-08).
- **Platform adapter contract tests:** the same test code on each OS: endpoint access control, peer rejection, atomic publish under crash, path round-trips, environment capture, detachment from a kill-on-close job, termination escalation.
- **Rendering:** golden images per GPUI backend for fonts, DPI, themes, wide and combining characters, images. Each platform has its own references.
- **UX:** keyboard-only flows, focus transitions between input editor and live cells, docking, lifecycle dialogs.
- **Storage:** large histories, quota pruning, kill during writes (no dangling references), migration from every released schema.
- **Accessibility:** automated AccessKit tree assertions per platform; manual Narrator/NVDA, VoiceOver, Orca passes per milestone.
- **Performance gates:** M-01…M-10 on fixed reference hardware per platform in phase, plus † metrics for WSL2.
- **ACP contract tests** (M5): ordering, cancellation, permission approve/deny, agent crash.

## 15.2 Compatibility matrix

Run on each platform in phase; for Windows, per ConPTY build (pinned and in-box):

- PowerShell 7, Windows PowerShell 5.1 (with PSReadLine installed), cmd, Git Bash/MSYS2; bash, zsh, fish on Linux, macOS, and WSL2; pwsh on Linux and macOS.
- User configurations: popular prompt themes, heavy rc files and profiles, `set -o vi`, custom completions.
- Full-screen and interactive programs: `vim`/`nvim`, `less`, `htop`/`btop`, `tmux` inside Console, `fzf`, `git` pagers and interactive rebase, `ssh` (with and without remote integration), `sudo` password prompts, Python and Node REPLs, `wsl.exe` launched from a native shell.
- Windows legacy console programs, `choice`, programs that change the code page.
- Unicode: combining marks, emoji ZWJ sequences, East Asian wide characters, IME (Japanese, Chinese, Korean), AltGr layouts (German, Polish, Swedish).
- SGR including 24-bit colour, cursor movement, scroll regions, alternate screen, DEC 2026.
- Bracketed paste, application keypad and cursor, modifyOtherKeys, kitty keyboard protocol, mouse modes, focus events.
- OSC 8, titles, OSC 52 policy, OSC 9/777, OSC 9;4.
- `TERM` behaviour locally and over SSH; DA1/DA2, XTVERSION, DECRQM.
- Resize with several clients at different sizes; floods; repeated clears; rapid alternate-screen toggles.

---

# 16. Requirements

**P0** = first usable product (end of M2). **P1** = public beta (end of M4). **P2** = later. Every requirement applies to every platform in phase (§13.1).

| ID | Requirement | Priority | Verified by |
|---|---|---|---|
| F-001 | Notebook surface with a kernel started from a profile | P0 | Scenario A |
| F-002 | Console-owned input editor with multi-line editing and history | P0 | Scenario A |
| F-003 | Full-level kernels for PowerShell 7, Windows PowerShell 5.1, and bash; Prompt level for cmd | P0 | Kernel contract tests, Spike K |
| F-004 | Full-level kernels for zsh and fish | P0 on their platforms | Kernel contract tests |
| F-005 | Command cells with exact command, status, exit status, duration, cwd | P0 | Scenario A |
| F-006 | Live cells: keyboard to the running program, interrupt, focus switching | P0 | Scenarios E, F |
| F-007 | Full-screen programs in the alternate screen | P0 | Scenario D |
| F-008 | Finished output as immutable logical lines, reflowed per client | P0 | Scenario A, sync property tests |
| F-009 | Background output cells | P0 | Scenario G |
| F-010 | Kernel completion in the input editor | P0 | Kernel contract tests |
| F-011 | Daemon-owned surfaces, documents, and runs, persisted in the store | P0 | Scenario C, storage tests |
| F-012 | GUI exit or crash keeps kernels running; reopen reconnects | P0 | Scenario C |
| F-013 | Session hosts: one per kernel session; daemon crash and upgrade keep kernels running | P0 (if Spike H passes) | Scenario R |
| F-014 | Workspaces, views, sidebar, splits, resize, focus navigation | P0 | UX tests |
| F-015 | Automatic layout persistence | P0 | Storage tests |
| F-016 | Lifecycle actions (§3.10) | P0 | Scenario L |
| F-017 | Kernel restart on the same surface | P0 | Scenario M |
| F-018 | Command palette and full keyboard operation | P0 | UX tests |
| F-019 | Search within a cell and a surface, including output not loaded | P0 | Integration tests |
| F-020 | Output budgets, pruning, and memory model (§10.3) | P0 | Scenario H |
| F-021 | Daemon autostart, detachment, single instance, idle exit (§6.8) | P0 | Platform contract tests |
| F-022 | SSH and other nested shells as live cells | P0 | Scenario O |
| F-023 | Pinned side-by-side ConPTY, Job Object containment, named-pipe IPC | P0 | Spike E |
| F-024 | Run again in place, run history, execution numbers | P1 | Scenario B |
| F-025 | Markdown cells; insert and move cells | P1 | Scenario I |
| F-026 | Runbooks: export and import Markdown; run all / from here with confirmation | P1 | Scenario I |
| F-027 | Compare two runs | P1 | UX tests |
| F-028 | CROP, `console show`, table/image/text/Markdown output | P1 | Scenario J |
| F-029 | Recognized JSON/CSV/Markdown output views | P1 | UX tests |
| F-030 | Kitty keyboard protocol and modifyOtherKeys | P1 | Compatibility matrix |
| F-031 | Kitty graphics protocol | P1 | Compatibility matrix |
| F-032 | Multiple windows; same surface in several panes; size authority | P1 | Scenario K |
| F-033 | Drag-and-drop docking with live preview; layout presets | P1 | UX tests |
| F-034 | Kernel manager listing all kernel sessions, including detached ones | P1 | UX tests |
| F-035 | Activity badges and notifications | P1 | UX tests |
| F-036 | Cross-surface search; retention settings; ephemeral and memory-only modes | P1 | Storage tests |
| F-037 | Restore after reboot with explicit or opt-in kernel restart | P1 | Scenario N |
| F-038 | WSL2 kernels with every guarantee of native kernels | P1 | Scenario P |
| F-039 | Environment-aware paths and translation (§13.4) | P1 | Scenario Q |
| F-040 | Profile auto-detection on every platform, including WSL2 distributions | P1 | Integration tests |
| F-041 | User prompt rendering; completeness check for multi-line input | P1 | Kernel contract tests |
| F-042 | Accessibility baseline (§8.5) | P1 | A11y tests |
| F-043 | Themes, fonts, keymaps, settings UI | P1 | UX tests |
| F-044 | CLI: `ls`, `open`, `show`, `runbook`, `daemon status|stop` | P1 | Integration tests |
| F-045 | Installers and updates that never end running kernels without consent | P1 | Scenario R |
| F-046 | Elevated profiles on Windows in an isolated daemon | P1 | Security review |
| F-047 | Contributor workflow: native build and test with `cargo` and `cargo xtask` only | P0 | CI |
| F-048 | Structured PowerShell results; additional kernels (Python, Nushell) | P2 | Kernel contract tests |
| F-049 | Nested structure from remote integration markers inside live cells | P2 | Compatibility matrix |
| F-050 | ACP agents, permission broker, agent cells, agent-run command cells | P2 (M5) | Scenario S |
| F-051 | Charts, diffs, file previews | P2 | — |

---

# 17. Milestones

**M0 — Foundations and spikes.** Repository, `cargo xtask`, CI (Windows runtime; Linux and macOS compile checks), `cargo deny`, pinned GPUI window, pinned ConPTY, local endpoints with contract tests, daemon skeleton with autostart and detachment, protocol handshake, store skeleton, benchmark harness. Spikes K, V, H, I, and E part 1 (§19), on Windows.
*Exit:* every spike has a recorded result and decision; a fresh Windows machine with the documented prerequisites can clone, build, test, and run a dev instance.

**M1 — Notebook vertical slice (Windows).** One surface in one window: PowerShell, Windows PowerShell, bash (Git Bash), and cmd kernels in session hosts; input editor with history and kernel completion; command cells, live cells, alternate screen, background output; finished output persisted and reflowed; GUI exit and reconnect.
*Exit:* Scenarios A, C, D, E, F, G pass on Windows; M-02, M-03, M-05 measured.

**M2 — Workbench (P0 complete on Windows).** Workspaces, views, sidebar, splits, palette, lifecycle actions, kernel restart, search, budgets and pruning, daemon crash and upgrade survival, SSH.
*Exit:* all P0 requirements pass on Windows; Scenarios H, L, M, O, R pass; a realistic workflow (API server, tests, shell, notes) survives GUI restart and daemon restart without losing a process.

**M3 — Notebook features and Linux.** Run again in place, run history, Markdown cells, runbooks, run all, compare runs, CROP and `console show`, recognized output views, WSL2 kernels (Spike E part 2), paths, profile detection, multiple windows. Linux joins the gates.
*Exit:* Scenarios B, I, J, K, P, Q pass on Windows and Linux; Spike S passes on both.

**M4 — Public beta.** macOS joins the gates. Docking with preview, presets, kernel manager, notifications, kitty graphics and keyboard, accessibility baseline, settings UI, keymaps, reboot restore, elevated profiles, installers and updaters on every platform, external security review.
*Exit:* all P1 requirements and the compatibility matrix pass on all three platforms and for WSL2; fuzzing clean for 72 CPU-hours; known limitations documented.

**M5 — Agents.** ACP client, permission broker, agent surfaces and cells, agent-run command cells, diff review, Claude through its ACP adapter.
*Exit:* agents add no dependency to core operation; approvals, cancellation, and data boundaries are enforced; at least two ACP agents pass the contract tests.

---

# 18. Acceptance scenarios

Each scenario runs on every platform in phase. P and Q are Windows-specific.

**A — First notebook.** *Given* a fresh install, *when* the user launches Console, *then* a default workspace and view open with one notebook surface running the default profile's kernel at Full level, with the input editor focused. *When* the user runs `git status`, *then* a command cell shows the exact command, its output, exit status 0, duration, and working directory, and the input editor is ready for the next command.

**B — Iterate.** *Given* a cell that ran `cargo test` and failed, *when* the user edits it to `cargo test parser` and runs it in place, *then* the cell shows the new run with a higher execution number, and the earlier run with its full output is one click away in the cell's run history. *When* the user compares the two runs, *then* their outputs are shown side by side.

**C — Close and return.** *Given* `cargo run` is running in a cell, *when* the user quits the GUI (or it is killed), *then* `cargo run` keeps running. On reopen, the same layout appears within M-07, the cell is still live, and the output produced while the GUI was closed is in the cell.

**D — Full-screen program.** *Given* an idle kernel, *when* the user runs `nvim notes.txt`, *then* the cell fills its pane with correct rendering, mouse, and keyboard. After `:q`, the cell is finished and the document contains exactly one cell for that run and no intermediate frames.

**E — REPL.** *Given* an idle kernel, *when* the user runs `python`, *then* the cell is live and focused, and typed lines reach Python and are answered. *When* the user presses Escape, *then* focus moves to the input editor and a command submitted there is queued. *When* Python exits, *then* the cell finishes and the queued command runs.

**F — Interrupt.** *Given* a running `ping -t localhost` (or `ping localhost`), *when* the user presses Ctrl-C in the live cell, *then* the program ends, the run shows *Interrupted*, and the kernel is idle with its state (cwd, variables) intact.

**G — Background output.** *Given* bash, *when* the user runs `(sleep 2; echo done) &`, *then* the cell finishes immediately, and two seconds later "done" appears in a background-output cell, not inside any command cell.

**H — Huge output.** *Given* a cell that writes 1 GB of text, *then* ingestion meets M-08, memory stays within §10.3, typing in another surface meets M-03 × 2, and afterwards the cell is collapsed with head and tail shown, search finds a line near the end, and earlier output beyond the surface budget shows "earlier output removed".

**I — Runbook.** *Given* a Markdown file with headings, notes, and three `pwsh` code blocks, *when* the user opens it as a runbook, *then* a surface shows Markdown cells and three command cells with no runs, and nothing has run. *When* the user chooses *Run all*, *then* Console lists the three commands for confirmation, runs them in order, and stops at the first failure.

**J — Rich result.** *Given* a local tool runs `console show results.csv`, *then* a sortable table appears attached to that run, and export and search use its fallback text. *Given* an invalid or oversized payload, an error item appears, no client crashes, and the producer gains no privilege.

**K — Two windows.** *Given* one surface shown in two windows, *when* both send input to a live cell, *then* input is serialized and both show identical state; the terminal size follows the most recently focused window that typed, and the other clips or letterboxes; finished output wraps to each window's width.

**L — Close a view.** *Given* a view with two running kernels, one of which is also shown in another view, *when* the user closes the view, *then* the dialog lists the exclusive kernel with *Keep running* / *End* and lists the shared one as unaffected. *Keep running* leaves it detached and visible in the kernel manager.

**M — Restart kernel.** *Given* a surface whose shell exited (`exit`), *when* the user chooses *Restart kernel*, *then* a new kernel session starts in the last working directory, a "Kernel restarted" cell appears, execution numbers start again at 1, and all earlier cells and runs remain.

**N — Reboot.** *Given* a workspace with three surfaces, *when* the machine reboots and Console starts, *then* workspaces, views, layouts, and history are restored; each surface shows "Session ended — system restart" with *Restart kernel*; only surfaces with opt-in auto-restart start a kernel, and no cell runs.

**O — SSH and untrusted output.** *Given* `ssh host` runs in a cell, *then* the cell is live until the connection ends. *Given* the remote side prints a title-setting sequence followed by a title-report request, *then* nothing is injected into the input; file-based kitty graphics from the remote side are rejected.

**P — WSL2.** *Given* Windows with an Ubuntu WSL2 distribution, *when* the user opens the detected "Ubuntu (WSL)" profile, *then* a notebook runs the distribution user's default shell at Full level, its cells show the WSL tag, and `console show results.csv` inside the distribution renders a table. *When* the GUI is quit and reopened, the kernel is still running. *When* `wsl --shutdown` runs from another surface, the WSL surface shows "Session ended — WSL stopped" with *Restart kernel*, and native surfaces and the daemon are unaffected.

**Q — Mixed environments.** *Given* a workspace root `C:\src\app` and a view with a PowerShell surface and a WSL2 bash surface, *when* the user drags `file.txt` from Explorer onto each, *then* the PowerShell input editor receives `'C:\src\app\file.txt'` and the WSL2 input editor receives `'/mnt/c/src/app/file.txt'`. Ctrl+clicking a `file://` link printed in the WSL2 surface opens the file at its `\\wsl.localhost\…` location.

**R — Engine crash and update.** *Given* five kernels with running cells, *when* the daemon is killed, *then* every kernel keeps running, a new daemon starts, and on reconnect every cell shows complete output. *When* the user installs an update and relaunches, *then* no kernel ends without an explicit choice.

**S — Agent (M5).** *Given* an ACP agent is enabled, *when* it wants to run a command or write a file, *then* Console shows the request, applies policy (ask by default), runs approved commands as visible command cells attributed to the agent, shows diffs before writing, records everything, and supports cancel.

---

# 19. Foundational decisions and validation

## 19.1 Decisions

Each decision gets an ADR in `docs/decisions/` with context, options, decision, consequences, and validation.

| ID | Decision | Rejected alternatives | Validated by | If validation fails |
|---|---|---|---|---|
| D-01 | The user model is a notebook: surfaces own documents of cells; command cells have runs; terminal grids exist only in live cells | A terminal grid with annotations; a block stream where each command gets its own terminal screen | Scenarios A–I | Not expected to fail; scenario failures are fixed within the model |
| D-02 | Console owns command input; Full-level kernels receive commands over a kernel channel through a kernel loop, never through the shell's line editor | Typing commands into the shell's line editor; Console as its own shell | Spike K | The affected shell runs at Prompt level |
| D-03 | One existing emulator library, behind `console-terminal`, inside the session host; libghostty-vt preferred | Writing an emulator; several backends; emulation in the daemon or GUI | Spike V | `alacritty_terminal` |
| D-04 | One session host process per kernel session owns the PTY, containment, emulator, and kernel channel; the daemon owns structure and history | PTYs in the daemon; handing PTY handles to a new daemon at upgrade | Spike H | The session engine runs inside the daemon; kernel sessions end with a daemon crash; upgrades keep the old daemon running until its kernels end |
| D-05 | Input events are encoded into bytes by the session host, using the terminal's current modes | Clients encode bytes against copied modes | Kernel and compatibility tests | — |
| D-06 | Finished output is immutable logical lines fetched by clients and wrapped by each client; only live screens are pushed | Daemon lays out text per client width | Spike S; sync property tests | — |
| D-07 | Protocol Buffers over local endpoints with major/minor negotiation; CROP in JSON | JSON everywhere; schemaless binary | M0 codec benchmark against M-04 | Hand-encoded hot messages inside a protobuf `bytes` field |
| D-08 | SQLite (WAL) for metadata; append-only chunk files for output; content-addressed assets | Everything in SQLite; everything in files | Storage tests; Spike S | — |
| D-09 | Windows is the reference platform; Linux and macOS join by phase (§13.1); code is platform-neutral from the start | Equal runtime gates on all platforms from the first day; Windows-only code | CI | — |
| D-10 | GPUI, pinned, confined to `console-ui` and `apps/console`; required gaps closed with a minimal patch on the pinned revision | Another UI framework; workarounds spread through the code | Spike I | Re-evaluate the UI framework before M1 if the gaps cannot be patched |
| D-11 | Pinned side-by-side ConPTY build for native Windows sessions | In-box ConPTY only; a Console fork of ConPTY | Spike E part 1 | Carry patches on the pinned build, offered upstream |
| D-12 | WSL2 kernels: a tiny agent inside the distribution relays a real Linux PTY to a Windows-side session host | `wsl.exe` under ConPTY only; GUI or daemon inside WSL | Spike E part 2 | `wsl.exe` under ConPTY at Prompt level |
| D-13 | Agents through ACP; commands run as visible command cells | A bespoke agent protocol; hidden agent terminals | M5 contract tests | — |
| D-14 | Installation and updates per platform that never force-close Console processes; versioned binaries | Servicing modes that end app processes on update | Scenario R per platform | — |

## 19.2 Validation spikes

All spikes run on Windows in M0 (Spike E part 2 and Spike S in M3), and are repeated on each platform as it enters its phase. A spike passes only with recorded evidence.

**Spike K — Kernel loops.** For PowerShell 7, Windows PowerShell 5.1, bash, zsh, and fish: implement the kernel loop and channel (§4.4) and run the kernel contract suite (§15.1) with representative user configurations (prompt themes, PSReadLine, heavy rc files, `set -o vi`). Measure M-05. Verify the bootstrap under default execution policy and Microsoft Defender's default configuration. Record per shell: level achieved, mechanism, known differences from typing the command at a prompt.

**Spike V — Emulator library.** Build Console's own binding to libghostty-vt's C ABI with the library built by `cargo xtask`, on Windows MSVC (then Linux and macOS in their phase). Pass the conformance suite; demonstrate obtaining rows as they leave the screen with soft-wrap flags and styles; demonstrate reply filtering for §12.2; check licences of everything in the build graph; measure memory per instance and parse throughput (M-08). Compare with `alacritty_terminal` on the same suite. Decide one; remove the other from the build.

**Spike H — Session hosts.** Run the session engine in a host process: measure M-03/M-04 overhead of the extra hop, memory per host, start-up time; kill the daemon under load with 20 busy kernels (including ConPTY sessions) and verify that every kernel survives, no output is lost, and a new daemon reconnects; verify detachment from kill-on-close jobs and process groups; verify version skew between a new daemon and old hosts.

**Spike I — Text input on GPUI.** On the pinned GPUI: IME composition (the platform's input method framework) in the input editor and in a live cell; AltGr and dead keys on German, Polish, and Swedish layouts; key location and modifier side; accessibility of an editable text field and polite announcements. List every gap and the patch that closes it.

**Spike E — Windows fidelity and WSL2.** Part 1 (M0): run the kernel contract suite and the marker, OSC, kitty keyboard and graphics, and DEC 2026 cases through the pinned and the in-box ConPTY, and record what arrives intact and in order. Part 2 (M3): build the WSL agent; compare with `wsl.exe` under ConPTY on fidelity, M-03/M-08, CROP, and lifecycle (`wsl --shutdown`, distribution idle); measure agent start-up cost per kernel session; confirm path translation.

**Spike S — Scale.** 10,000 cells and 1,000,000 output lines in one surface; 20 surfaces with 100 MB each. Meet M-06, M-08, M-10. Verify no per-frame work proportional to history, flat IPC volume during floods, pruning under budget, and fetch latency for distant history.

---

# 20. Risks

| Risk | Severity | Mitigation |
|---|---|---|
| Kernel loops behave differently from typed input in some shells or user configurations (aliases, job control, `read`, traps, prompt hooks) | Critical | Spike K with real configurations; kernel contract suite; Prompt level as fallback per shell; known differences documented |
| The input editor feels worse than the shell's own line editor for power users (vi-mode, custom key bindings, completion quality) | High | Kernel completion from the shell's own system; Console history; keymap customization; vi-style editing mode (P1); user feedback before beta |
| Users with elaborate prompts lose them | Medium | Prompt rendering from the kernel (F-041) |
| Session host per kernel adds latency or memory | High | Spike H with budgets; the engine runs in-process if it fails (D-04) |
| ConPTY reorders or drops sequences | Critical | Pinned build, Spike E, documented limitations; markers are written by Console's own integration, so their exact form can be adapted to what survives |
| Emulator library unsuitable on Windows (binding, build, licences) | High | Spike V; fallback library; adapter isolates the choice |
| GPUI gaps in input methods or accessibility | High | Spike I; minimal patches on a pinned revision |
| Output floods or huge single runs exhaust memory or disk | High | Budgets per process (§10.3), backpressure (§6.5), pruning while running |
| Escape-sequence or rich-output abuse | Critical | Trust zones, no echo-back, presentation-only markers, limits, fuzzing (§12) |
| Runbooks used to trick users into running commands | High | Never auto-run; confirmation listing commands; imported markers; provenance on cells |
| Daemon killed by launcher job teardown on Windows, or by desktop session scope on Linux | High | Breakaway flags, scheduled-task fallback, systemd user units; contract tests from inside kill-on-close jobs |
| Security software flags a launch mechanism | High | §12.3: no evasion; mechanisms checked under Defender before adoption; simple, documented mechanisms only |
| WSL agent fails on some distributions | High | Static musl builds, checksum-verified install, `wsl.exe` fallback, at least two distributions in the matrix |
| Windows/WSL2 path confusion | High | `EnvPath` everywhere; translation only at explicit boundaries (§13.4) |
| Linux or macOS regress while Windows leads | High | Compile checks on every change; platform phases with dated gates; adapter contract tests shared across OSes |
| Sync protocol grows complex again | Medium | Three data kinds with one mechanism each (§7.4); new sync features must fit one of them or come with an ADR |
| Scope creep into a shell language or IDE | Medium | Non-goals (§1.4); structured kernels only through the kernel protocol |
| Licence conflicts | High | Independent implementation; `cargo deny` allowlist |

---

# 21. Decisions of the product owner

Decided on 18 November 2026:

1. **Licence:** MIT OR Apache-2.0.
2. **History on disk by default**, within budgets.
3. **Default kernel on Windows:** PowerShell 7.
4. **Platform phases:** Linux by the end of M3, macOS by the end of M4.
5. **Escape in live cells** returns to the input editor.
6. **Run-all confirmation** for the user's own notebooks: always.
7. **Elevated profiles** after the beta security review.
8. **Minimum OS versions:** Windows 10 22H2 and macOS 13 (and a glibc baseline for Linux).

---

# 22. References

These describe external projects and standards, not Console.

- Semantic prompts (OSC 133): https://gitlab.freedesktop.org/Per_Bothner/specifications/blob/master/proposals/semantic-prompts.md
- XTerm control sequences: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
- Kitty graphics protocol: https://sw.kovidgoyal.net/kitty/graphics-protocol/
- Kitty keyboard protocol: https://sw.kovidgoyal.net/kitty/keyboard-protocol/
- Windows pseudoconsole: https://learn.microsoft.com/windows/console/creating-a-pseudoconsole-session
- Windows Terminal and OpenConsole (ConPTY source): https://github.com/microsoft/terminal
- Windows Terminal shell integration: https://learn.microsoft.com/windows/terminal/tutorials/shell-integration
- WSL interoperability and `WSLENV`: https://learn.microsoft.com/windows/wsl/interop
- GPUI (Zed): https://github.com/zed-industries/zed/tree/main/crates/gpui
- libghostty: https://ghostty.org
- `alacritty_terminal`: https://github.com/alacritty/alacritty
- Agent Client Protocol: https://agentclientprotocol.com/
- AccessKit: https://accesskit.dev/
- Project Jupyter (notebook model): https://jupyter.org/

---

# Changes since 2.0

1. §7.4: output line indexes count segments of at most 16 KiB with a "continues" flag; background and startup output are fetched by their cell.
2. §7.3: a malformed request is answered `Unsupported`.
3. §7.3: insert, move, and submit carry no revision.
4. §5.3: rows erased by ED 2 before they scroll off are not run output; a "cleared here" marker is recorded.
5. §10.2: Windows chunk publish uses `SetFileInformationByHandle(FileRenameInfoEx)` instead of `MoveFileExW`.
6. §4.3: kernel channel gains `init`, `rebind`/`rebound`, the process ID in `Hello`, the in-band hello marker, the optional output marker `O`, and a threat-model paragraph.
7. §4.4, §4.8: the kernel adds each run's text to the shell's history; type-ahead is counted in the start marker; the host decides `Interrupted`.
8. §13.6: Git Bash and other MSYS2/Cygwin shells (Prompt level) and fish (Full level pending).
9. §21: the product owner's decisions of 18 November 2026 are recorded.
10. Header: version 2.1.
11. §8.4, §19.2 (amended 18 November 2026, product owner): IME composition uses the platform's input method framework; Windows no longer names TSF (Spike I: IMM32 meets every measured case; ADR-110).
