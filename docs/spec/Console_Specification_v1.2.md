# Console

## Product & Technical Specification

**Version:** 1.2 (platform-parity revision; supersedes 1.1)
**Date:** 14 November 2026
**Status:** Design specification — ready for technical review; not yet implemented
**Primary technologies:** Rust, GPUI
**Product category:** Terminal-born, extensible development environment
**Architecture stance:** **Structured-content-first**, GPU-rendered, persistent, terminal-compatible, AI-pluggable
**Platforms:** Windows, Linux, and macOS as **equal tier-1 targets** from the first milestone. Primary development host: Windows. Terminal sessions may run natively or inside WSL2 distributions.

> **Product thesis:** Console turns the terminal from a set of short-lived text grids into a persistent, composable environment for developer workflows. The terminal stays first-class and reliable. Commands, processes, rich results, tools, and later coding agents become first-class structured objects around it.

**Conventions.** The keywords MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119/RFC 8174. Numeric defaults marked *(tunable)* are starting values for benchmarking, not contractual. Statements about external projects are dated facts with a reference; everything else is Console's design.

---

# 1. Executive summary

Console is a native desktop development environment built in Rust with GPUI. It combines:

1. A fast, terminal-compatible shell experience.
2. Built-in multiplexing backed by a daemon, independent of application windows.
3. A sidebar-centered workspace navigator and dockable, rearrangeable surfaces.
4. A **typed block stream** as the primary representation of commands, output, rich content, and future agent activity.
5. Persistent surfaces and layouts with explicit resource lifecycle management.
6. GPU rendering for terminal glyphs **and** native UI, images, diffs, and other rich content.
7. Standards-based integration points (shell-integration OSC markers, kitty graphics, Agent Client Protocol) so agentic features can be added without making the terminal depend on AI.
8. **Equal support for Windows, Linux, and macOS**, including first-class WSL2 sessions on Windows, so that the same workspace model, features, and quality gates apply on every platform (§11).

**Decisive choice:** Console does **not** organize its architecture around one global VT character grid with semantic annotations layered on top. Its primary content representation is an ordered, typed, virtualized document of blocks. Terminal-protocol state exists inside terminal-compatible active regions and the full-screen (alternate-screen) context, where correctness requires it. The block document is the organizing model; a terminal grid is an implementation detail of particular block types.

This is a deliberate bet. Warp's published block architecture shows the core pattern is viable in production [R1]. The parts Console must still prove are its multiplexer persistence, multi-client behavior, and segmentation edge cases (§5.5). Validation spikes (§14.3) make the bet testable.

## 1.1 What Console is — and is not

**Console is:**

- A terminal-born, local-first development workbench.
- An interactive process manager and multiplexer with graphical affordances.
- A structured, navigable environment for shell commands and their results.
- A host for multiple typed surfaces, beginning with terminal surfaces.
- A platform on which agent workflows can later be built.

**Console is not:**

- A mandatory AI assistant or an account-dependent cloud service.
- A full IDE or code-editor replacement at launch.
- A Jupyter clone that imposes notebook execution semantics on shells.
- A tmux UI that reproduces tmux's session/window/pane hierarchy.
- A general-purpose web browser or an unrestricted extension runtime.

## 1.2 Product principles

| ID | Principle | Consequence |
|---|---|---|
| P-01 | Terminal fidelity is non-negotiable | Real shells and interactive TUIs MUST work correctly, even when the UI is block-oriented. |
| P-02 | Structured by default | Typed, navigable blocks are the default output experience wherever reliable metadata exists. |
| P-03 | Presentation ≠ execution | Closing or rearranging UI MUST NOT implicitly kill a process. |
| P-04 | Simple by default, powerful on demand | One surface can fill the window; split layouts are optional. |
| P-05 | Sidebar first | Navigation centers on workspaces and views, not tab bars. |
| P-06 | Native interaction quality | Keyboard-first commands coexist with discoverable drag-and-drop docking. |
| P-07 | Performance is a feature | Heavy output, long histories, many sessions, and rich content stay responsive (§2.4). |
| P-08 | Local-first and private | Core terminal functions work fully offline without an account. |
| P-09 | Open integration boundaries | AI and other integrations use versioned, preferably standard protocols rather than core dependencies. |
| P-10 | Standards where they exist | PTYs, escape sequences, OSC 133/7/8/52, kitty graphics and keyboard protocols, and ACP are used at their boundaries; Console invents protocols only where none fits. |
| P-11 | Platform parity | Windows, Linux, and macOS are tier-1 at every milestone. A feature is not "done" until it works and passes its gates on all three, or has a documented, platform-specific equivalent (§11.1). |
| P-12 | Native per platform, uniform above the adapter | OS differences (PTY vs ConPTY, signals vs console events, sockets vs named pipes, path syntax) are contained in platform adapters. Domain, protocol, block, and UI code is platform-neutral. |

---

# 2. Audience, use cases, and success criteria

## 2.1 Primary audience

- Software engineers running several services, builds, test watchers, Git workflows, and REPLs.
- CLI-centric developers who want shell familiarity with a better visual workflow.
- Engineers working across several repositories or contexts.
- Windows developers who mix native tools (PowerShell, cmd, MSVC, .NET) with Linux toolchains inside WSL2, and who need both in one environment.
- Advanced terminal users who need SSH, Neovim, TUIs, and persistent processes.
- Future users of coding agents who need traceable commands, permissions, diffs, and task history.

## 2.2 Core jobs to be done

**J1 — Continue where I left off.** Open Console and regain my workspaces, views, history, scroll positions, and still-running processes.

**J2 — Manage complex work without fighting panes.** Move a terminal, split, resize, maximize, or save a view without restarting anything.

**J3 — Understand what happened.** Navigate command boundaries, copy or rerun a command, see exit status, find a failed test, collapse huge output.

**J4 — Use existing tools unmodified.** Bash, Zsh, Fish, PowerShell (7.x and Windows PowerShell 5.1), cmd, SSH, Neovim, htop/btop, less, compilers, and watchers behave correctly — natively on each OS and inside WSL2 distributions.

**J4a — Mix Windows and WSL2 freely.** On Windows, open a PowerShell surface and an Ubuntu (WSL2) surface side by side in one view, with the same blocks, persistence, search, and lifecycle guarantees for both.

**J5 — See richer results.** Images and structured tables render when supported; plain output stays useful and portable.

**J6 — Add agentic workflows when desired.** Agent runs, tool executions, permissions, and reviewable changes live in the same environment.

## 2.3 Non-goals for the first public release

- Synchronized multi-user cloud workspaces.
- Browser-based client.
- Attaching to a Console daemon on another machine (plain SSH inside a terminal is in scope).
- Built-in general-purpose source editor or Git hosting client.
- Notebook runtime or kernel protocol.
- Marketplace for arbitrary native plugins.
- Agent autonomy or background code modification without explicit authorization.
- Keeping an OS process alive across reboot. A reboot ends processes; only metadata, history, and restart intent are restored. The same applies to a WSL2 VM shutdown (`wsl --shutdown`, Windows update, VM crash).
- WSL1 as a supported session environment. WSL1 distributions MAY work through the plain `wsl.exe` path (§6.8) but are not in the compatibility matrix.
- Running the Console GUI or daemon *inside* WSL2 (WSLg). Console on Windows is a native Windows application; WSL2 is a place where sessions run.

## 2.4 Success metrics

Targets are **engineering goals to benchmark, not promises**. Every result records hardware, OS, display refresh rate, build profile, and dataset. Regressions beyond 10% against the stored baseline fail CI performance gates and require explicit sign-off.

**The same targets apply on Windows, Linux, and macOS.** Each platform has its own stored baseline on fixed reference hardware, and a regression on any one platform fails the gate. Where a platform adds an unavoidable hop (ConPTY's console host on Windows, the WSL2 VM boundary), the hop is measured separately, and the total still has to meet the target. Metrics marked † are also measured for WSL2 sessions.

| ID | Metric | Initial target | Measurement |
|---|---|---:|---|
| M-01 | Warm GUI launch to interactive window | p95 < 500 ms | Daemon already running, warm caches |
| M-02† | Keypress-to-photon for local echo | p95 ≤ 20 ms at 60 Hz; ≤ 12 ms at 120 Hz | Instrumented echo path, input event timestamp → frame presented |
| M-03 | Daemon hop overhead within M-02 | p95 ≤ 1 ms | Daemon-side timestamps, input received → delta sent |
| M-04 | UI frame time while scrolling | p95 ≤ 16.7 ms; no frame > 50 ms | Wheel/trackpad/scrollbar traces on a 1M-line, 10k-block history |
| M-05† | Reconnect to running local session | p95 < 300 ms | IPC connect → first usable frame |
| M-06† | Output flood | ≥ 50 MB/s sustained ingestion of plain text; input echo p95 ≤ 50 ms during the flood | Dumping a 1 GB file in one session (`cat` on POSIX and WSL2; a native Rust fixture writer on Windows, so the shell's own speed is not measured) while typing in another |
| M-07 | Idle CPU | GUI < 1% of one core; daemon < 0.2%; daemon timer wakeups ≤ 1 Hz | 10-minute idle trace, cursor blink off, no output |
| M-08 | Memory | Resident memory stays within configured budgets (§5.6); no growth after budgets are reached | 100 MB+ emitted output per session, 20 sessions |
| M-09 | Lifecycle correctness | Zero unintended process terminations | Lifecycle integration suite (§14) |

---

# 3. Terminology and domain model

Terms differ across tools: tmux uses *session → window → pane*; editors use *workspace*, *group*, and *view* differently. Console uses familiar words with the precise meanings below.

## 3.1 Canonical vocabulary

| Term | Definition | Persisted? |
|---|---|---|
| **Workspace** | Named organizational context: optional root directories, settings, ordered list of views. Top-level sidebar entity. | Yes |
| **View** | Named, persistent working arrangement: a layout tree of panes. The primary object selected in the sidebar. | Yes |
| **Pane** | A leaf of a view's layout tree that places one surface. Holds per-placement state (scroll anchor, follow-output mode). A pane is **not** a process. | Yes (in layout) |
| **Surface** | Persistent, typed working object with stable identity, a content document, and resource bindings. A terminal surface is the first kind. | Yes |
| **Resource** | Daemon-managed execution object. v1 kind: **Terminal Session** (PTY + child process + terminal state). Future kinds: agent run, tool execution. | Metadata yes; live state until exit |
| **Block** | Typed content unit in a surface's ordered content document. | Per retention policy |
| **Attachment** | Runtime binding between a connected client's pane and a surface. Not persisted; recreated on connect. | No |
| **Layout Preset** | Reusable layout shape, separate from any live view (§4.4). | Yes |
| **Launch Spec** | What a terminal session was started with: execution environment, program, args, cwd, environment overrides. Used for explicit restart. | Yes |
| **Execution Environment** | Where a session's processes run: the **host** OS (Windows, Linux, or macOS) or a named **WSL2 distribution** on a Windows host. Determines path syntax, shell discovery, integration injection, and signal/termination semantics (§6.8). | Yes (in Launch Spec) |

*Change from 1.0:* "Project" is dropped as a vocabulary term; workspace roots cover it. Attachment state that must persist (scroll anchor, follow mode) now lives on the Pane.

### Why `Surface` rather than `Session` for UI identity?

A terminal session is one execution resource. A surface may display a terminal, an agent conversation, or a future notebook. Surfaces are stable objects that outlive the resources they bind (a restarted shell is a new session bound to the same surface); panes merely position surfaces.

### Why keep `View`?

Users need a sidebar item for a preserved spatial arrangement. Single-surface and multi-surface views follow identical rules. A view is not a template: selecting it never spawns processes.

## 3.2 Relationship model

```text
consoled (per-user daemon; authoritative)
├── Workspace Registry
│   └── Workspace A
│       ├── View: Development ── Layout Tree ── Pane → Surface: API
│       │                                     └─ Pane → Surface: Tests
│       └── View: Monitoring ─── Layout Tree ── Pane → Surface: Logs
├── Surface Registry
│   ├── Surface: API   → Terminal Session 01J…A (Running)
│   ├── Surface: Tests → Terminal Session 01J…B (Exited 0)
│   └── Surface: Logs  → Terminal Session 01J…C (Running)
├── Resource Manager (terminal sessions; later agent runs)
└── Content Store (block documents, assets, indexes)

console (GPUI app; one process, N windows)
└── Window → active View → Panes ⇄ Attachments
```

**Ownership rules (normative):**

- A workspace organizes views and supplies defaults. It never determines process lifetime.
- A view owns its layout, not the processes behind its surfaces.
- A pane references exactly one `SurfaceId`. A surface MAY appear in several panes and views at once.
- A surface binds zero or more resources; in v1 a terminal surface binds at most one live terminal session.
- Every resource has exactly one lifecycle owner: the daemon's resource manager.
- A surface with no pane referencing it is **unplaced**. A resource whose surface is unplaced is **detached**. Detached resources keep running and appear in the resource manager (F-015). The system MUST NOT terminate a resource because its reference count reached zero.
- Deleting a workspace or view follows the confirmation flow in §4.5; it never terminates resources silently.

## 3.3 Stable identifiers

All entity IDs are opaque **UUIDv7** values (time-ordered, which gives good index locality in SQLite), wrapped in distinct Rust newtypes: `WorkspaceId`, `ViewId`, `PaneId`, `SurfaceId`, `ResourceId` (with `TerminalSessionId` as a typed alias for terminal resources), `DocumentId`, `BlockId`. Names may be duplicated, renamed, or localized; they are never keys. Cross-component messages carry IDs plus revision numbers, never UI labels.

## 3.4 Example domain shapes (illustrative Rust)

```rust
struct Workspace { id: WorkspaceId, title: String, roots: Vec<EnvPath>,
                   view_ids: Vec<ViewId>, settings: WorkspaceSettings, revision: u64 }

struct View { id: ViewId, workspace_id: WorkspaceId, title: String,
              layout: LayoutNode, focused_pane: Option<PaneId>, revision: u64 }

enum LayoutNode {
    Leaf(Pane),
    Split { axis: Axis, children: Vec<(f32 /* weight */, LayoutNode)> },
}

struct Pane { id: PaneId, surface_id: SurfaceId,
              scroll_anchor: ScrollAnchor, follow_output: bool }

struct Surface { id: SurfaceId, kind: SurfaceKind, title: String,
                 document_id: DocumentId, bindings: Vec<ResourceBinding>,
                 launch_spec: Option<LaunchSpec>, config: SurfaceConfig }

enum SurfaceKind { Terminal, Agent /* future */, Extension(ExtensionKindId) /* future */ }

struct LaunchSpec { env: ExecEnv, program: String, args: Vec<String>,
                    cwd: Option<EnvPath>, env_overrides: Vec<(String, String)> }

enum ExecEnv {
    Host,                                   // native Windows, Linux, or macOS
    Wsl { distro: String },                 // WSL2 distribution on a Windows host
}

/// A path tagged with the environment whose syntax it uses. Never a bare
/// PathBuf across component boundaries: a Windows path, a POSIX path, and a
/// path inside a WSL2 distro are different things (§11.3).
enum EnvPath {
    Host(PathBuf),
    Wsl { distro: String, path: String },   // POSIX path inside the distro
}
```

These are domain pseudotypes, not a stable API. Workspace `roots` use `EnvPath` as well, so a workspace may have a root on the Windows filesystem, a root inside a WSL2 distro, or both. The schema allows n-ary splits; the v1 UI MAY restrict itself to binary splits.

*Change from 1.0:* the `CommandStream` and `Notebook` surface kinds are removed from the v1 schema. A terminal surface already is a command stream, and notebooks are a P2 idea that will be added through `Extension` or a new kind when designed.

---

# 4. Primary UX and visual system

## 4.1 Default application shell

```text
┌─────────────────────────────────────────────────────────────────────────────┐
│ Console   Backend / Development              ⌕  Command Palette       ⋯   │
├───────────────────┬─────────────────────────────────────────────────────────┤
│ WORKSPACES        │ API SERVER                                              │
│ ▾ Backend         │ $ cargo run                                            │
│   ● Development   │ ✓ Listening on :3000                                  │
│     Monitoring  ◆ │                                                        │
│     Debugging     ├─────────────────────────┬──────────────────────────────┤
│ ▸ Infrastructure  │ TESTS                   │ SHELL                        │
│                   │ $ cargo test            │ $ git status                 │
│ + New workspace   │ ✗ 2 failed  (exit 101)  │ On branch main               │
├───────────────────┴─────────────────────────┴──────────────────────────────┤
│ Backend   4 running · 1 detached                          Daemon: connected │
└─────────────────────────────────────────────────────────────────────────────┘
```

The sidebar lists **workspaces and named views**, not every PTY. Views show activity badges (§4.8, `◆`). The resource manager and command palette list all sessions, including detached ones.

**No tab bar.** Users dock panes, switch views, and move between workspaces without terminal tabs. If local stacking is ever needed, it is added as a layout capability, not a mandatory hierarchy.

## 4.2 Adaptive minimalism

- Sidebar visible by default; collapsible via shortcut and toolbar control.
- Zen mode hides navigation, status bar, and chrome.
- Pane headers appear on hover, focus, or keyboard navigation.
- No empty decorative bars or duplicate breadcrumbs.
- Layout proportions persist per view; panes enforce a minimum of 20 columns × 4 rows *(tunable)*.
- Dark and light themes (dark default), high-contrast themes, reduced-motion support.
- Every action is reachable from the command palette, which shows its shortcut.
- **Platform-appropriate conventions.** Default keymaps follow each platform (Cmd on macOS; Ctrl, with Ctrl+Shift for terminal-conflicting chords such as copy/paste, on Windows and Linux). Window chrome, menus, and dialogs follow native conventions: menu bar on macOS, in-window menu on Windows and Linux, client-side or server-side decorations on Linux as the compositor requires. The layout, sidebar, and feature set are identical on all three.
- Surfaces show their execution environment when it is not the host (e.g., a small "WSL · Ubuntu" tag in the pane header and the sidebar tooltip).

## 4.3 Docking

Required interactions:

1. Drag a surface from a pane header, the resource manager, or the sidebar.
2. Hover over a target pane: show left/right/top/bottom/center drop zones.
3. Show a **live preview** of the resulting layout; the real layout is unchanged until drop.
4. Drop to split, move, or (center) replace the target pane's surface.
5. Escape cancels; every committed operation is undoable.
6. Keyboard equivalents exist for all operations (`Move Surface Left`, `Split Right`, `Focus Pane Down`, …).

"Magnetic" means drop zones snap to the nearest valid target with a visible highlight. Docking operations are **layout transactions** on `View.layout`. They MUST NOT spawn, suspend, or terminate a resource.

**Replace is not delete:** replacing a pane's surface leaves the former surface intact. If it becomes unplaced, its resource becomes detached (§3.2) and remains reachable from the resource manager.

## 4.4 View behavior

- Selecting a view restores its last arrangement and pane scroll positions.
- Views are live, persistent objects, not templates.
- Layout changes autosave after a 500 ms debounce *(tunable)*.
- One-pane views are fully supported and show no split UI.
- **Layout presets** store a layout shape with named slots. Applying a preset to a view places the view's existing surfaces into slots in order. Empty slots show a "choose or create surface" placeholder, so applying a preset never starts processes. Surfaces that don't fit become unplaced, and Console lists them before the user commits.
- Several windows MAY show the same view. Focus and hover state are per window; layout is shared. Concurrent layout edits use optimistic concurrency: a write carrying a stale `revision` is rejected, the client refreshes and the user's operation is retried once automatically.

## 4.5 Lifecycle actions (single source of truth)

| Action | Effect on presentation | Effect on processes | Confirmation |
|---|---|---|---|
| **Close pane** | Removes the pane from the layout | None; surface may become unplaced → resource detached | None. A transient toast offers *Undo* / *Terminate*. |
| **Close view** | Removes the view (archived for 7 days *(tunable)*) | User chooses for each affected resource | If closing would detach live resources: dialog listing them with *Keep running* (default) / *Terminate* / *Cancel*. Resources shown in other views are listed separately and are never terminated by this action. |
| **Delete workspace** | Removes the workspace and its views | Same as closing all its views | Same dialog, aggregated |
| **Remove surface** | Deletes the surface and its history | Requires its resource to be exited, or explicit termination in the same dialog | Always confirms (destructive) |
| **Terminate session** | Surface shows the exited state; history kept | Escalating, with a 5 s *(tunable)* grace period per step (§6.6). **Linux/macOS/WSL2:** SIGHUP to the session's process group, then SIGKILL. **Windows native:** close the pseudoconsole (attached processes receive `CTRL_CLOSE_EVENT`), then terminate the session's Job Object. | Confirm if a foreground process other than the shell is running |
| **Restart session** | Same surface, new session | Starts a new resource from the Launch Spec; old ID retired | None if exited; otherwise *Terminate & restart* |
| **Quit GUI** | Closes all windows | None; daemon keeps sessions running | None by default. A setting adds a quit prompt listing running sessions. |
| **Clear history** | Deletes blocks by scope (block / surface / workspace / all) | None | Confirms for scopes larger than a block |

Invariant: **dropping a GPUI entity, closing a window, or losing a client connection MUST NOT terminate a resource.**

## 4.6 Command-level UX

When shell integration provides boundaries (§5.4), each command block shows:

- Command text (marked *unverified* when it comes from an untrusted source, §5.4), cwd, start/end time, duration, exit status.
- Running / succeeded / failed / interrupted / unknown state using color, icon, and text, never color alone.
- Actions: collapse/expand, copy command, copy output, rerun (types the command into the prompt; never auto-executes), search within block, bookmark, export.
- Very large outputs collapse automatically beyond 5,000 rows *(tunable)*, showing a head and tail preview.

Without integration, output is shown as a continuous terminal region (§5.4) with no invented metadata. Console MUST NOT infer command text or exit codes from visible prompt text.

## 4.7 Input editing strategy

v1 uses normal shell input: the shell's line editor (readline/ZLE/fish/PSReadLine; cmd's built-in line editing) draws into the prompt block and owns key handling. Console provides native selection, copy/paste, block navigation, and palette actions around it.

A future **Console Input Editor** (multiline editing, rich completion) MUST be negotiated through shell integration with a per-shell fallback, and MUST NOT capture keys that belong to the shell or to running programs.

## 4.8 Activity and notifications (new)

Multiplexing many sessions is only useful if the user knows when an unseen session needs attention. For surfaces not currently visible:

- Sidebar views and resource-manager entries show badges for: new output, bell (BEL), command finished (success/failure), and process exited.
- Desktop notifications fire for: commands longer than 10 s *(tunable)* that finish in a non-visible surface, and program-requested notifications (OSC 9 / OSC 777). Program-requested notifications are rate-limited and can be disabled per workspace. Delivery uses the native mechanism on each platform: Windows toast notifications (which require a registered AppUserModelID and Start-menu shortcut, created by the installer), the macOS UserNotifications framework, and the freedesktop notification service on Linux.
- OSC 9;4 progress reports appear as a progress indicator on the pane header and sidebar entry.

---

# 5. Structured-content-first architecture

## 5.1 Core decision

Each surface has one **content document**: an ordered sequence of typed blocks. Renderers, navigation, search, persistence, export, accessibility, and future agent output all use this model.

```text
SurfaceContentDocument
├── PromptBlock        (prompt + typed input, per shell integration)
├── CommandBlock       (metadata; owns its TerminalOutput region)
├── TerminalOutput     (VT-compatible region; grid while active, compacted after)
├── ImageBlock / TableBlock / TextBlock   (rich output, §8)
└── … future: Diff, AgentMessage, ToolCall
```

There is **no universal, authoritative VT grid for a surface's history.** Each active terminal region owns a VT state instance sized to the PTY; finished regions are compacted into immutable text runs with style intervals. The alternate screen is a separate context beside the block list (§5.7).

The pattern is close to Warp's published model. Warp gives each terminal block its own grids, keeps a mutable cell-grid representation only for the active region, stores scrollback in compact flat storage, places full-screen programs in a separate alt-screen grid beside the block list, and indexes block heights in a sum tree for logarithmic viewport lookup [R1]. Console designs and tests its own implementation; it does not reuse Warp code (§12.2).

## 5.2 Block types

Core kinds are few and stable; payloads are schema-versioned so new kinds don't force product-wide upgrades.

| Kind | Purpose | Mutability | Priority |
|---|---|---|---|
| `Prompt` | Prompt and in-progress input region | Mutable while editing | P0 |
| `Command` | Command identity and execution metadata; parent of its output region | Mutable until finished | P0 |
| `TerminalOutput` | VT-compatible output region | Grid while active; compact after | P0 |
| `GenericOutput` | Output with no reliable boundaries (no integration, or between commands) | As TerminalOutput | P0 |
| `Text` | Markdown/plain formatted content | Append/replace | P1 |
| `Image` | Raster image with dimensions and alt text | Immutable | P1 |
| `Table` | Typed, sortable table | Versioned replace | P1 |
| `Error` | Parse failures, unsupported payloads, diagnostics | Immutable | P0 |
| `Chart`, `Diff`, `AgentMessage`, `ToolCall` | Future rich and agent content | Versioned | P2 |

### Block envelope (illustrative)

```rust
struct BlockEnvelope {
    id: BlockId,
    document_id: DocumentId,
    parent: Option<BlockId>,          // e.g., TerminalOutput → Command
    kind: BlockKindId,                // e.g. "console.table"
    schema_version: u32,
    origin: ContentOrigin,
    trust: Trust,                     // Verified | Unverified
    lifecycle: BlockLifecycle,        // Active | Finished | Interrupted
    created_at: Timestamp, updated_at: Timestamp,
    payload_ref: PayloadRef,
    revision: u64,
}

enum ContentOrigin {
    Shell { session: TerminalSessionId },
    RichOutput { session: TerminalSessionId, producer_pid: Option<u32> }, // CROP, §8.2
    Agent { run: ResourceId },                                           // future
    Extension { extension: ExtensionId },                                // future
}
```

**Provenance is visible.** The UI MUST distinguish verified local metadata and typed content from claims that arrive in the terminal byte stream (for example, from a remote host over SSH).

## 5.3 Terminal content flow

```text
child process ──PTY──▶ PTY reader (daemon thread, bounded buffer)
                          ▼
                 VT parser (per session, ordered)
                   ├─ shell markers (OSC 133 / OSC 7 / Console OSC) ─┐
                   ├─ mode switches (alt screen, keyboard, mouse)     │
                   ├─ graphics (kitty APC), clipboard (OSC 52), etc.  │
                   └─ print/cursor/style ops                          │
                          ▼                                           ▼
                 Block Session Controller ◀─────────── segmentation state machine
                   ├─ opens/closes blocks; routes ops to the active VT instance
                   ├─ manages the alt-screen context
                   └─ emits versioned document deltas
                          ▼
                 Content store (daemon) ──subscriptions──▶ GUI clients (§6.5)
```

**Invariants:**

- PTY bytes of a session are processed strictly in order, and markers are applied at their exact byte position.
- An op can only change the active region it belongs to. Finished blocks are immutable except for reflow (§5.5).
- No terminal byte is dropped or reordered (§6.4).

**PTY sources by platform.** "PTY" above means the platform's pseudoterminal as delivered by the `console-pty` adapter: a POSIX PTY master on Linux and macOS; a ConPTY output pipe for native Windows sessions; and a real Linux PTY inside the distro, relayed by the WSL session host (§6.8), for WSL2 sessions. Everything downstream of the PTY reader is identical on all platforms.

**ConPTY caveat.** ConPTY is not a byte-transparent channel: its console host maintains its own screen buffer and re-renders it as VT. Third parties have reported that ConPTY did not forward unrecognized sequences (such as custom DCS) and could reorder OSC sequences relative to surrounding text; Warp forked ConPTY to fix this [R17]. Recent ConPTY releases improve passthrough of unknown sequences [R18]. Console's segmentation depends on markers arriving at their exact byte position, so for native Windows sessions Console MUST:

1. Ship a pinned, side-by-side ConPTY build (`conpty.dll` with its matching console host from the Windows Terminal project) rather than relying on whichever inbox version the OS provides, so behavior does not vary with the Windows build. The DLL and console host are versioned and shipped together as a matched pair [R19].
2. Validate marker ordering, OSC 133/7 passthrough, the Console-private OSC, kitty graphics APC, and DEC 2026 through that build in Spike E (§14.3), and record any sequences that do not survive as known limitations or as patches to carry.
3. Treat ConPTY-specific startup output (e.g., its mode-setting sequences at creation) as transport noise that never creates blocks.

WSL2 sessions do not go through ConPTY when the WSL session host is used (§6.8), which is one of the main reasons for that design.

## 5.4 Shell integration and segmentation

**Standards used.** Console uses the semantic-prompt markers OSC 133 `A` (prompt start), `B` (input start), `C` (output start), and `D[;exit]` (command end), as described in the FinalTerm-derived semantic-prompts proposal [R10] and documented by VS Code [R3]. It uses OSC 7 for the working directory. Console-specific metadata (exact command line, shell PID, integration version) is carried in a Console-private OSC whose number is fixed in the protocol ADR and checked against known registrations to avoid collisions.

**Injection.** Console injects integration **automatically** without editing user rc files or profiles, using each shell's documented startup hooks. User configuration still loads normally. Some shells, such as recent fish versions, emit OSC 133 themselves; Console then uses the native markers and adds only its own metadata. Injection can be disabled globally, per workspace, or per surface.

| Shell | Environments | Injection mechanism | Integration level |
|---|---|---|---|
| Bash | Linux, macOS, WSL2, Git Bash/MSYS2 on Windows | `--init-file`/`--rcfile` wrapper that sources the user's rc first | Full (A/B/C/D, exit code, cwd) |
| Zsh | Linux, macOS, WSL2 | Wrapper `ZDOTDIR` that chains to the user's | Full |
| Fish | Linux, macOS, WSL2 | `XDG_DATA_DIRS` vendor config | Full |
| PowerShell 7.x (`pwsh`) | Windows, Linux, macOS | `-NoExit -Command` bootstrap that dot-sources the user's `$PROFILE`, then wraps `prompt` and hooks PSReadLine to emit `C` on accept | Full; exit code derived from `$?`/`$LASTEXITCODE` |
| Windows PowerShell 5.1 | Windows | Same as `pwsh`, with a 5.1-compatible script | Full |
| cmd.exe | Windows | `PROMPT` environment variable containing OSC 133 `D`/`A`/`B` and OSC 9;9 (cwd), as documented for Windows Terminal [R20] | **Partial:** prompt boundaries and cwd only; cmd cannot report the previous command's exit code, so blocks show "exit unknown" |

Rules for Windows-specific shells:

- PowerShell injection MUST work under the default execution policy without changing it. The bootstrap is passed as a command argument rather than as a script file; if a policy still blocks it (for example, enforced by group policy), Console falls back to `NotIntegrated` and says so once per surface.
- Scripts are generated with the line endings and encoding each shell requires (LF for POSIX shells, including when they run under WSL2 or MSYS2; UTF-8 for PowerShell). The repository enforces this with `.gitattributes` (§11.4).
- For **WSL2 sessions**, injection happens inside the distro: the WSL session host (§6.8) places the POSIX scripts in a per-user directory in the distro and starts the shell with the same mechanisms as on Linux. The session nonce is passed to the distro via `WSLENV` [R21] (or directly by the session host), and never appears on any command line.

Remote shells (over SSH) are integrated only if the user installs the integration script there; Console provides a copyable one-liner for POSIX shells and for PowerShell.

**Segmentation states:**

```text
NotIntegrated: all output → GenericOutput blocks (a new block starts after each
               full clear, ED 2/3, or after 30 min idle *(tunable)*)

Integrated:  PromptStart(A) → Input(B) → Executing(C) → Finished(D[exit]) → PromptStart(A)
                                        └─ AltScreen enter/exit ─┘
```

**Rules:**

1. **Markers are presentation-only.** OSC 133 and OSC 7 can only create or close blocks and set display metadata. They can never trigger actions, file access, or privileged behavior. That is why markers from any source, including SSH sessions and nested shells, are accepted.
2. **Trust labeling.** Metadata is `Verified` only when it arrives on the locally injected channel with the per-session nonce (passed to the injected script at spawn and never printed). Everything else (remote markers, natively emitted markers, programs that echo marker sequences) is `Unverified` and shown as such. Exit codes and command text from unverified sources are displayed but labeled.
3. **Nesting.** The `aid` parameter of the semantic-prompts proposal [R10] distinguishes nested shells (e.g., a shell started inside a shell, or SSH). Blocks from an inner shell nest under the outer command block. When `aid` is absent and markers conflict, Console falls back to the innermost-wins rule and labels the boundaries `Unverified`.
4. **Malformed or missing markers.** Console MUST keep all output visible. A command missing `D` is closed when the next `A` arrives and marked `Interrupted`/exit unknown. Markers that arrive out of order are ignored and logged at debug level.
5. **Payload limits.** Marker payloads are length-limited (4 KiB *(tunable)*), UTF-8 validated, and control characters are stripped before display.
6. **No inference.** Console MUST NOT claim a command string or exit code it did not receive.

## 5.5 Active-region semantics (new; resolves 1.0 ambiguities)

A program writing to the PTY believes it owns a screen of `rows × cols`. Console reconciles this with blocks as follows:

1. **Per-block screen.** When a command starts (OSC 133 `C`), its output region gets a fresh VT state sized to the PTY, with the cursor at row 0, column 0. Absolute cursor addressing, cursor reports (CPR/DSR), scroll regions, and erase operations all act on this per-block screen. Rows that scroll off its top become immutable history of the same block.
2. **No reaching back.** Cursor movement cannot leave the current block's screen, so finished blocks are protected by construction. A program that expects to overwrite the prompt line (rare) sees an empty row instead. That is a known, accepted deviation, covered by the compatibility matrix.
3. **Output without trailing newline.** When `D` arrives with the cursor not at column 0, the block ends there. The next prompt always starts a new block (Scenario F). The UI may show a "no newline at end" marker.
4. **Clear screen.**
   - At the prompt (`clear`, Ctrl-L, ED 2/3 while in the Prompt state): earlier blocks are **scrolled out of view, not deleted**. The view jumps so the new prompt is at the top, and history remains reachable by scrolling up. A setting can make `clear` collapse earlier blocks instead.
   - During a command: ED 2 clears that block's screen only; ED 3 (clear scrollback) clears that block's history only.
5. **Output between commands.** Bytes that arrive after `D` and before the next `A` (e.g., background jobs) go into a `GenericOutput` block. Bytes that arrive while the user is editing go into the Prompt block's screen, as in a normal terminal. The shell redraws the prompt as usual.
6. **Resize and reflow.** Finished blocks store logical lines with soft-wrap flags and reflow to any width per client. The active block's screen reflows according to the VT library's reflow rules. The alt screen is never reflowed; the application redraws after the resize notification (SIGWINCH on Linux, macOS, and WSL2; a `WINDOW_BUFFER_SIZE_EVENT` delivered through `ResizePseudoConsole` for native Windows console programs).
7. **Synchronized output.** DEC private mode 2026 (synchronized update) is honored: the daemon holds deltas for the active region until the update ends or after a 150 ms *(tunable)* timeout.

## 5.6 Active versus historical storage and virtualization

- **Active storage:** VT state for active regions only, provided by the selected VT library (§12.1) behind a `console-terminal` adapter so it can be replaced.
- **Historical storage:** append-only chunks containing UTF-8 text, a line index with soft-wrap flags, style runs keyed by byte offset, and hyperlink/semantic annotations. Compaction runs off the hot path after a block finishes.
- **Ownership of content:** the daemon holds documents. Clients fetch historical ranges on demand (§6.5); the GUI never needs a whole history in memory.
- **Height index (GUI):** a sum tree over blocks aggregating rendered heights, giving O(log n) viewport lookup. A block's height before its content is fetched is *estimated* from line counts and per-line display widths the daemon reports (≈4 bytes per line), then corrected once the block is laid out. Invalidation is keyed by `(block revision, width, font metrics)`.
- **Virtualization:** only visible blocks, and only visible rows inside large blocks, are laid out and rendered.
- **Budgets *(tunable)*:** 32 MB in-memory history per session, beyond which older chunks are evicted to disk; 200 MB on disk per surface; 4 GB total, pruned oldest-first. Pinned and bookmarked blocks are kept within the quota. Raw-byte debug capture is off by default and bounded to 16 MB when enabled.
- **Binary or pathological output** (e.g., `cat` of a binary file) MUST NOT cause unbounded allocation. Invalid UTF-8 is replaced at decode time and the original bytes are not stored.

## 5.7 Alternate screen and terminal fidelity

Full-screen programs are not notebook cells. Entering the alternate screen (DECSET 1049/1047/47) switches the pane to an **alt-screen context** with its own VT state at PTY size, containing:

- Cursor addressing, scroll regions, character attributes, 24-bit color.
- Mouse modes (X10, 1000/1002/1003, SGR 1006), focus events (1004), bracketed paste (2004).
- Keyboard modes: application cursor/keypad, xterm modifyOtherKeys, and the kitty keyboard protocol (P1) [R13].
- Resize behavior per §6.3.

The alt-screen context belongs to the session, not to a block. When it ends, the timeline returns. The command block records the invocation, duration, and exit status but does not store intermediate TUI frames. A text snapshot of the last alt-screen frame MAY be kept for accessibility and search (default off).

**Compatibility mode:** a per-surface toggle shows the session as a single continuous terminal region (classic terminal behavior). This is a presentation choice over the same document and does not change the architecture.

## 5.8 Rich output and the notebook influence

Console borrows from notebooks in **content and presentation**, not execution semantics.

- v1 (P1): images, tables, Markdown/text blocks, export of selected blocks as text, Markdown, or JSON.
- Later (P2): charts, diffs and file previews, interactive widgets with controlled capabilities.

Two input routes:

1. **Terminal graphics compatibility:** kitty graphics protocol [R4] (§8.1).
2. **Console Rich Output Protocol (CROP):** a typed channel for local producers over the daemon socket (§8.2).

Console never executes UI code taken from terminal bytes or payloads. Producers submit data; Console chooses a trusted renderer.

---

# 6. Multiplexer and persistent session backend

## 6.1 Process model

- `console`: the GPUI desktop application (one process, any number of windows).
- `consoled`: the per-user daemon that owns PTY master handles, child process lifecycles, VT state, block documents, ordered input, and authoritative IDs.
- `console` CLI subcommands (same binary as the GUI or a thin separate binary): `console ls`, `console open [dir]`, `console attach-view <name>`, `console show <file>` (CROP reference producer), `console daemon status|stop`.
- `console-wsl-host` (Windows only): a small static Linux binary (x86_64 and aarch64, musl) that the daemon starts inside each WSL2 distribution in use. It owns the Linux PTYs for that distro's sessions and relays them to `consoled` (§6.8). It is not a daemon in its own right and holds no durable state.

All three platforms use the same process model. On Windows the binaries are `console.exe` and `consoled.exe`; the GUI binary is built for the Windows GUI subsystem, and the CLI entry point is a console-subsystem binary (or the GUI binary attaches to the parent console), so `console ls` prints to the invoking terminal.

Frontends connect over an authenticated local IPC channel (§6.5).

**Why a separate process:** closing, crashing, or updating the GUI MUST NOT terminate running shells. The boundary also allows multiple windows, the CLI, headless testing, and future remote adapters.

**Limitation:** the base design protects processes across **GUI** exit and crash. A `consoled` crash closes PTY masters, which normally sends SIGHUP to the children on Linux and macOS. On Windows, it closes the pseudoconsole handles and, because session Job Objects are created with kill-on-close, ends the sessions as well. For WSL2 sessions, the session host notices that its connection is gone and hangs up its PTYs. Surviving daemon restarts (crash or upgrade) is addressed in §6.7.

## 6.2 Session state machine

```text
Creating ──fail──▶ Failed
   └──ok──▶ Running ◀── any number of attach/detach
              ├── child exited ──────────────▶ Exited(status)        (history kept)
              ├── terminate requested ─▶ Terminating ─▶ Exited(signal)
              └── daemon lost the PTY ──────▶ Lost                   (after daemon restart)

Exited | Lost | Failed ── explicit restart ──▶ new session (new ResourceId) bound to the same surface
```

A restarted process always gets a **new resource ID**. The surface keeps its identity and history, and Console inserts a "Session restarted" divider block. Old IDs are never reused.

## 6.3 Multiple attachments

All authorized attachments MAY send input. A PTY has exactly one size at any time.

- Input is serialized in a per-session queue; the daemon assigns one monotonic sequence number, preserving each client's order.
- An indicator appears when another client has typed into the session in the last 10 s *(tunable)*.
- **Size authority:** the most recently focused attachment that received keyboard input. Resizes are debounced (50 ms) and clamped to the minimum pane size.
- Other attachments render the session at its real size: clipped with scrollbars if smaller, letterboxed if larger. They never resize the PTY on their own. Finished blocks reflow to each client's own width (§5.5).
- P2: an explicit size lock for shared or remote use.

## 6.4 Backpressure and fairness

- Each session has bounded input and output queues. PTY reading and parsing run on daemon worker threads, never on GPUI's main thread.
- **Parsing is lossless and ordered.** When a client can't keep up, the daemon coalesces deltas for that client (it sends the latest state of visible rows instead of every intermediate change). Bytes are never dropped.
- When parsing itself can't keep up past the session's budget, the daemon stops reading the PTY for that session. The kernel's PTY buffer (or, on Windows, the ConPTY output pipe; for WSL2, the session host's bounded relay window) then blocks the writer, which is standard terminal flow control. Other sessions are scheduled fairly (round-robin per parse quantum), so one noisy session cannot starve the rest.
- Derived work (indexing, link detection, search) is deferred during sustained output and catches up afterward. If derived work is dropped, a diagnostic records it.
- Graphics, CROP, and marker payloads have size limits and decode-time limits.

## 6.5 Local IPC protocol

**Transport:** one abstract "local endpoint" in `console-protocol`, with a native implementation per OS. All implementations give the same guarantees: user-private, peer-authenticated, ordered, stream-oriented.

| Platform | Endpoint | Access control | Peer check |
|---|---|---|---|
| Linux | Unix domain socket in `$XDG_RUNTIME_DIR/console/` | Directory `0700` | `SO_PEERCRED`; reject other UIDs |
| macOS | Unix domain socket in a `0700` per-user directory | Directory `0700` | `getpeereid`; reject other UIDs |
| Windows | Named pipe `\\.\pipe\console-<channel>-<user SID hash>`, created with `FILE_FLAG_FIRST_PIPE_INSTANCE` | DACL granting access only to the user's SID (and SYSTEM); remote clients rejected (`PIPE_REJECT_REMOTE_CLIENTS`) | `GetNamedPipeClientProcessId`, then compare the client process token's user SID; reject mismatches |
| WSL2 session host ↔ daemon | stdio pipes of the `wsl.exe` process that launched the host (§6.8) | Inherited handles only; nothing listens | Implicit: the daemon spawned the host |

The named pipe is preferred over Windows `AF_UNIX` sockets because its ACL and peer-identity checks are standard and well understood, and because AF_UNIX sockets created on the Windows filesystem cannot be reached from WSL2 anyway.

**Framing and encoding:** length-prefixed frames. The client↔daemon schema uses **Protocol Buffers** (`prost`), because §6.7 requires protocol evolution across versions and protobuf has well-understood forward/backward compatibility rules. A benchmark in M0 confirms decode cost for delta streams. If it fails the M-03 budget, the hot delta messages may use a hand-rolled binary encoding inside a protobuf `bytes` field, without changing the outer schema. CROP (§8.2) uses JSON, because its producers are arbitrary programs in any language and its volume is low.

**Handshake:** protocol `major.minor`, client kind (gui/cli/crop), client version, capabilities. Same major means compatible; minor changes are additive only.

| Message family | Examples |
|---|---|
| Queries | List workspaces, views, surfaces, resources; fetch block range; search |
| Commands | Create session, send input, resize, terminate, restart |
| Layout ops | Dock/move surface, set split weights, rename view (carry `revision`) |
| Subscriptions | Subscribe to a document with a viewport window; resource status; notifications |
| Streams | Document deltas, alt-screen deltas, activity events |
| Snapshots | Session, document (windowed), workspace state |
| Errors | Typed error codes: `StaleRevision`, `NotFound`, `PermissionDenied`, `QuotaExceeded`, `Unsupported`, `Internal` |

**Viewport subscriptions.** A client subscribes to a document with a window (the block ID range plus a margin). It receives full deltas inside the window, and only metadata deltas (heights, line counts, lifecycle) outside it. Scrolling moves the window. This keeps IPC volume proportional to what is visible, not to output rate.

**Reliability:** mutating requests carry an operation ID and are idempotent within a 5-minute *(tunable)* window. Streams carry per-document sequence numbers. A reconnecting client sends its last sequence number and receives the deltas since then, or a windowed snapshot if the delta log has been pruned.

## 6.6 Process environment and terminal identity

- The daemon runs as the current user; root is never required.
- Spawn uses an explicit Launch Spec: program, args, cwd, environment overrides, locale.
- **Environment:** inherited from the user's login environment. Per platform:
  - **macOS:** captured once from a login shell at daemon start, because GUI apps don't inherit the shell environment.
  - **Linux:** inherited from the session/systemd user environment; optionally captured from a login shell (setting).
  - **Windows:** rebuilt from the registry (system and user `Environment` keys, with `PATH` merged) at each spawn, not inherited from the daemon's own block. This way a long-running daemon picks up changes such as a `PATH` entry added by an installer, which a process started from Explorer would otherwise miss.
  - **WSL2:** the distro's own login environment, plus only the Console variables listed below, forwarded through `WSLENV` or set by the session host. Windows `PATH` interop follows the distro's `wsl.conf`.
- Console-internal secrets are never exported. Set on every platform: `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=Console`, `TERM_PROGRAM_VERSION`, `CONSOLE_SESSION_ID`, and the CROP endpoint variables (§8.2). Native Windows programs generally ignore `TERM`; it is set for MSYS2/Git Bash, Cygwin, and cross-platform tools that read it.
- **Encoding:** UTF-8 everywhere. Windows sessions run with the console code page set to UTF-8 (65001) for both input and output. Programs that force a legacy code page are a known compatibility case, tested in §14.2.
- **Why `xterm-256color`:** a custom `TERM` breaks programs on remote hosts that lack the terminfo entry. A Console terminfo entry MAY be offered later as opt-in. Capabilities beyond xterm's are discovered through standard queries (DA1/DA2, XTVERSION, DECRQM, kitty keyboard query), and Console answers them.
- **Process containment and termination:**

  | Environment | Containment | Interrupt | Graceful end | Forced end |
  |---|---|---|---|---|
  | Linux, macOS | Own session/process group (`setsid`) | Ctrl-C byte via PTY (line discipline sends SIGINT) | SIGHUP to process group | SIGKILL to process group |
  | Windows native | ConPTY + a Job Object per session (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; nested jobs allowed) | Ctrl-C via ConPTY input (console delivers `CTRL_C_EVENT`) | `ClosePseudoConsole` (`CTRL_CLOSE_EVENT` to attached processes) | `TerminateJobObject` |
  | WSL2 | Linux process group inside the distro, owned by the session host | As Linux | Session host sends SIGHUP | Session host sends SIGKILL |

  The domain layer exposes only `interrupt`, `terminate` and `kill` operations. The mapping above lives in `console-pty`.
- Per-workspace default cwd and environment overrides apply at spawn only. A running shell's cwd changes independently (tracked through OSC 7, or OSC 9;9 for cmd and PowerShell). Reported cwds are stored as `EnvPath` in the session's environment and translated only for display or for cross-environment actions (§11.3).
- A repository root is not treated as a security boundary.

## 6.7 Daemon lifecycle, upgrades, and survival (new)

**Start and discovery:**

- Exactly one daemon runs per user per release channel (stable and preview use separate sockets). The GUI or CLI starts it on demand when the socket is absent, using a lock file to avoid races.
- The daemon MUST be detached from the launching GUI on every platform, with standard I/O redirected to its log:
  - **Linux:** its own session (`setsid`), started as a transient systemd user unit (`systemd-run --user`) when systemd is available. Otherwise teardown of the desktop environment's app scope could kill it.
  - **macOS:** its own session (`setsid`). A detached child of the app is sufficient for v1; a LaunchAgent is evaluated before beta.
  - **Windows:** created with `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`, and never inside a job that the GUI or its launcher could close. Otherwise a launcher that runs the GUI in a kill-on-close job (some IDEs, terminals, and test harnesses do) would take the daemon down with it. If breakaway is not permitted, the GUI starts the daemon through a broker that is not in the job (e.g., a one-shot Task Scheduler task registered by the installer). Spike C verifies this.
- **Single instance:** the lock is a lock file on POSIX and a named mutex in the user's session namespace (`Local\console-<channel>`) on Windows.
- The daemon exits by itself after 10 minutes *(tunable)* with no live resources and no clients. All durable state is in the store, so this loses nothing.
- Logging out of the OS session may end the daemon and its children, depending on OS policy (e.g., systemd-logind `KillUserProcesses` on Linux; on Windows, sign-out always ends the user's processes). Console documents this and does not work around it.

**Version skew and upgrades:**

- Updating the app MUST NOT terminate running sessions without explicit user consent.
- Daemon binaries are installed at versioned paths. The updater never replaces or deletes a binary that a running daemon uses. On Windows this is also a hard OS constraint, since a running executable cannot be overwritten. Old versions are garbage-collected only when no process holds them. The same applies to the bundled ConPTY pair and to `console-wsl-host` copies inside distros (versioned file names; the old copy is removed when unused).
- The installer and update mechanism MUST NOT force-close running Console processes. On Windows this rules out any packaging or servicing mode that shuts down an app's processes to apply an update; per-user installation into versioned directories is the baseline (ADR-014).
- The GUI MUST support the current and the previous protocol major, so a one-release-old daemon is always usable. A new GUI keeps using a compatible older daemon until the user restarts it or its sessions end; then the new daemon starts.
- If the running daemon is older than that window, the GUI shows *"N sessions are running in an older Console engine"* with *Leave them running* (they continue headless and stay reachable via `console ls` and the CLI; the GUI starts a new daemon on the next channel socket for new work) / *Restart engine (terminates N sessions)* / *Cancel*.
- **Live upgrade without losing sessions is a P1 goal on all three platforms, chosen by Spike D (§14.3).** Two candidates:
  - (a) **Handle handoff:** the old daemon serializes state and passes the PTY handles to the new daemon. On POSIX this is fd passing over `SCM_RIGHTS`. On Windows, pipe handles can be duplicated into the new daemon (`DuplicateHandle`), but the pseudoconsole handle itself is not designed to be transferred between processes, so resize and close after a handoff are unproven. Each platform would need its own mechanism.
  - (b) **Per-session PTY holders:** each session's PTY (POSIX PTY master, or ConPTY plus its Job Object) is held by a small stable `console-pty-holder` process that relays to the daemon, as in dtach/abduco-style designs. This also makes sessions survive a daemon *crash*, at the cost of one extra process and one extra local hop per session. It works the same way on all three platforms, and for WSL2 the session host already plays this role (§6.8).
  - Because of P-11, Spike D weighs uniformity across platforms explicitly. Candidate (a) is acceptable only if it is proven on Windows as well.
- **Daemon crash (v1 contract):** after a restart, sessions whose PTY was lost are marked `Lost`, their history up to the last flushed chunk is kept, and the surfaces offer *Restart*. With candidate (b), sessions survive instead.

## 6.8 WSL2 sessions (new)

On Windows, a terminal surface can run in a WSL2 distribution (`ExecEnv::Wsl`). WSL2 sessions MUST offer the same features and guarantees as native sessions: blocks, verified shell integration, persistence across GUI exit, multi-client attach, lifecycle actions, search, and CROP.

**Primary mechanism: WSL session host.** For each distribution in use, the daemon starts `console-wsl-host` inside the distro with `wsl.exe --distribution <name> --exec <host path>`, connected to the daemon by that process's stdio pipes (not by a console). The session host:

- allocates **real Linux PTYs** inside the distro and spawns shells there, so programs see a genuine Linux terminal: `SIGWINCH`, process groups, termios, and `/dev/pts`. Bytes go from the Linux PTY to the daemon without passing through ConPTY;
- multiplexes all of that distro's sessions over one framed channel (a minimal subset of the §6.5 protocol: spawn, input, resize, signal, output, exit), with per-session flow control;
- injects shell integration and passes the session nonce (§5.4);
- serves CROP inside the distro on a Unix socket in a `0700` directory, and forwards validated messages to the daemon. Producers inside WSL2 use the same `CONSOLE_CROP_SOCKET`/`CONSOLE_CROP_TOKEN` contract as on Linux (§8.2), and `console show` is available inside the distro as a Linux binary;
- reports the distro's cwd paths in POSIX form, which the daemon stores as `EnvPath::Wsl`.

The host binary is copied into the distro under a versioned name in a per-user directory. That copy is verified against a checksum before every start, because the distro filesystem is user-writable. It runs as the distro's default user (or the user named in the profile) and never as root.

**Fallback: plain `wsl.exe` under ConPTY.** If the host cannot be installed or started (e.g., a locked-down distro, an unsupported architecture, WSL1), the session runs `wsl.exe` under ConPTY like any native program. It gets ConPTY fidelity (§5.3), integration where the injected scripts can be delivered, and no CROP. The surface shows that it is in fallback mode.

**Lifecycle interactions:**

- A running session host keeps its distro alive. When the last WSL session of a distro ends, the host exits and WSL's normal idle shutdown applies.
- `wsl --shutdown`, a WSL VM crash, or a Windows update that restarts WSL ends all WSL sessions. Affected sessions become `Lost` and follow §10.3 (history kept, *Restart* offered). The daemon itself keeps running.
- Live daemon upgrade (§6.7) also covers WSL sessions: the new daemon reconnects to the existing session hosts (whose channel is re-established through a handoff, or through holder processes under candidate (b)), or the WSL sessions stay with the old daemon until they end.

**Discovery:** installed distributions and their default users are enumerated through `wsl.exe --list --verbose` (with the per-user Lxss registry key as a fallback). Each WSL2 distro becomes an auto-detected profile (F-043). The distro's default shell is read from `/etc/passwd` inside the distro, not assumed.

Spike E (§14.3) validates this design and compares it with the fallback.

---

# 7. GPUI frontend, rendering, and interaction

## 7.1 GPUI's role and status

GPUI owns windows, focus, keymaps and actions, native controls, docking UX, block presentation, text shaping and glyph placement, and GPU scene generation. GPUI entities are **projections** of daemon state; they never own PTYs.

Status as of this revision: GPUI is the UI framework of Zed, which reached 1.0 in April 2026 and ships on macOS, Windows, and Linux [R5]. GPUI as a standalone library has no published API stability guarantee, and several community forks exist. Console MUST pin an upstream revision, keep GPUI-specific code inside `console-ui`/`console-render`, and upgrade it deliberately with smoke tests **on all three platforms**.

GPUI uses a different native backend on each platform: Metal on macOS, Vulkan (via Blade) on Linux, and DirectX 11 with DirectWrite on Windows [R22]. Console treats these as three renderers to test, not one. Golden-image tests, frame-time gates, and GPU-memory budgets run against each backend. Renderer-specific defects are tracked per platform, and none of them blocks a release on another platform.

## 7.2 Rendering pipeline

```text
daemon deltas (windowed) → subscription coordinator → presentation models (revisioned, cached)
   → height index + viewport → visible blocks/rows → layout → glyphs, quads, images → GPUI scene
```

- The UI consumes **document deltas**, never raw PTY bytes.
- Stable block IDs and revision keys prevent rebuilding unchanged subtrees.
- Output updates are batched per frame. Local echo is not delayed beyond the next frame.
- Glyph shaping, grapheme measurement, and text runs are cached. Image decoding runs off the UI thread. GPU textures have a budget of 256 MB *(tunable)*, evicted LRU.
- "Follow output" mode is per pane. Any deliberate scroll-up disables it; scrolling to the bottom or pressing End re-enables it.
- Fonts: ligatures configurable (off by default in terminal regions), fallback chain for symbols and emoji, cell-grid alignment for terminal regions, and proportional text allowed in rich blocks. Default monospace font and emoji fallback are chosen per platform from fonts that ship with the OS (e.g., Cascadia Mono and Segoe UI Emoji on Windows, SF Mono and Apple Color Emoji on macOS, the fontconfig `monospace` alias and Noto Color Emoji on Linux), so a fresh install looks right with no downloads.
- DPI: per-monitor DPI awareness on Windows (Per-Monitor v2), Retina scale factors on macOS, and fractional scaling on Wayland. Moving a window between monitors with different scale factors re-lays out without a visible glitch, and terminal cell metrics are recomputed per scale.

## 7.3 Layout engine

View layouts are split trees whose leaves are panes. Drag previews build a draft tree that is committed as one atomic, revisioned mutation.

Initial operations: split, resize (mouse or keyboard), move surface to another pane/view/window, swap, replace, maximize/restore (non-destructive), undo/redo (per view, 100 steps *(tunable)*), apply preset (§4.4). No nested tab groups in v1.

## 7.4 Input routing

Priority order:

1. Modal dialogs and overlays.
2. App-reserved bindings (a small default set; all rebindable), unless **passthrough** is active for the pane.
3. The active surface's handler.
4. The terminal key encoder, which follows the session's current keyboard mode (legacy, modifyOtherKeys, or kitty keyboard protocol flags).

A palette action "Send next key to terminal" covers intercepted keys. Pasted text is sanitized (§13.2) and wrapped in bracketed-paste markers when mode 2004 is set. Console warns before pasting multi-line text into a shell prompt without bracketed paste *(setting)*. Newlines in pasted text are sent as CR on every platform, as a keyboard would, so a paste behaves the same under bash, PowerShell, and cmd. IME composition, dead keys, and non-US layouts are in the test matrix (§14.2).

Platform-specific input requirements:

- **Windows:** AltGr is treated as a character-producing modifier, not as Ctrl+Alt, on layouts that use it. IME composition goes through TSF. Native console programs receive key events through ConPTY's input encoding (including its win32-input-mode where the console host requests it), so Ctrl-key combinations, function keys, and modifiers reach `cmd`, PowerShell/PSReadLine, and TUI programs intact.
- **macOS:** Option-as-Meta is configurable per side (left/right Option). Cmd shortcuts are app-reserved by default.
- **Linux:** both X11 and Wayland input paths, including IME through the platform's input-method framework (IBus/Fcitx via text-input on Wayland).
- **Clipboard:** the native clipboard on each platform. On Linux, both the CLIPBOARD and PRIMARY selections; middle-click paste from PRIMARY is configurable (on by default on Linux, unavailable elsewhere).

## 7.5 Accessibility

The block model is an accessibility advantage: every command is a discrete, labeled node instead of an undifferentiated screen of text.

- Accessibility tree via AccessKit (macOS NSAccessibility, Windows UIA, Linux AT-SPI) [R16]. Equal screen-reader quality is required on all three platforms: VoiceOver (macOS), Narrator and NVDA (Windows), and Orca (Linux). GPUI has reportedly gained AccessKit integration in 2026, based on downstream forks and component libraries. M0 MUST confirm this on the pinned revision; if it is absent, it is a release-blocking risk (§19).
- Exposed: sidebar tree, views, panes, and each block as a node with role, label (command text, status, exit code, duration), and its output text. The active region is announced politely (rate-limited). The alt screen exposes the current screen text.
- Keyboard-only operation of everything, with a logical focus order (sidebar → pane headers → blocks → dividers).
- Text scaling, high-contrast themes, reduced motion, and no color-only status.
- Large searches are virtualized and cancellable. Progressive rich output reserves space to avoid layout jumps.

---

# 8. Graphics and rich content protocols

## 8.1 Compatibility graphics and OSC features

Supported in order:

1. Text, Unicode (grapheme clusters, wide characters), SGR styling, OSC 8 hyperlinks, cursor semantics. (P0)
2. Kitty graphics protocol, raster images and placements [R4]. Transmission by direct (inline) data is supported. File-based and shared-memory transmission is accepted only from local sessions, only for files readable by the user, and never when the stream comes through SSH. (P1)
   - **WSL2 sessions** count as local for file-based transmission. The file path is resolved and read inside the distro by the WSL session host, with the distro user's permissions, and the decoded data is forwarded under the same quotas. Shared-memory transmission is rejected for WSL2 sessions, because POSIX shared memory does not cross the VM boundary.
   - **Native Windows sessions:** the kitty protocol's POSIX shared-memory transmission maps to named file mappings in the user's session namespace. It is accepted only if Spike E shows the sequences pass through ConPTY intact; otherwise direct transmission only.
3. Sixel and iTerm2 inline images only if user demand justifies them. (P2)

Graphics placements belong to the block whose region was active when they arrived and scroll with it. Placements in the alt screen are discarded when it ends.

Other OSC handling: titles (OSC 0/2) are sanitized, length-limited, and shown as the surface subtitle. Notifications (OSC 9/777) and progress (OSC 9;4) follow §4.8. Clipboard follows §13.2.

All terminal-originated graphics are **untrusted**. They are decoded under memory/time quotas (max 50 MP and 100 MB decoded per image; 256 MB per session *(tunable)*).

## 8.2 Console Rich Output Protocol (CROP)

CROP is Console's own versioned protocol for typed rich results. It is **not** a public standard.

**Transport:** local only. Each terminal session's environment contains `CONSOLE_CROP_SOCKET` (the local endpoint path) and `CONSOLE_CROP_TOKEN`, a random capability token scoped to that session. A producer connects, presents the token, and submits JSON messages. Payloads are attached to the session's currently active command block (or a named one). These variables are not forwarded over SSH by default, so CROP is local by construction.

The endpoint is the platform's native local endpoint (§6.5): a Unix socket path on Linux and macOS, a named-pipe name on Windows, and a Unix socket inside the distro (served by the WSL session host) for WSL2 sessions. Producers that use the reference client libraries or `console show` never need to know which; the variable's value is opaque. File paths inside CROP messages (e.g., an asset by reference) are interpreted in the producer's execution environment.

**Reference producer:** `console show <file>` renders images, CSV/TSV/JSON tables, and Markdown, so tools get rich output without writing protocol code. In a non-Console terminal it falls back to printing text.

```json
{
  "crop": 1,
  "kind": "console.table",
  "schema_version": 1,
  "target": "active_command",
  "fallback_text": "parse 12.4\nrender 8.1",
  "payload": {
    "columns": [{"name": "name", "type": "string"}, {"name": "duration_ms", "type": "number"}],
    "rows": [["parse", 12.4], ["render", 8.1]]
  }
}
```

**Requirements:**

- Schema validation; message limit 1 MB, larger binaries uploaded as assets by reference (max 100 MB *(tunable)*).
- Every block records provenance (session, producer PID when available).
- `fallback_text` is required, and is used for export, search, accessibility, and unsupported clients.
- Unknown kinds or versions render as an `Error` block with the fallback text; they never crash the client.
- Trusted renderers only: producers cannot inject UI nodes or code.
- Interactive callbacks (P2) are capability-scoped, permission-checked, and audited.
- The token is invalidated when the session ends.

## 8.3 Notebook-inspired experiences

Notebook surfaces are a **future** surface type. If built, they may use cells and kernels, but shells keep PTY and process semantics. Shared block types let notebook and command output appear together while staying truthful about origin.

---

# 9. AI and agent extensibility

## 9.1 AI-pluggable, not AI-native

Console MUST be fully functional with no model provider configured. Launching terminals, workspaces, persistence, reconnection, search, and history never depend on any AI service. Agent support is optional and post-core (Milestone 6).

## 9.2 Agent integration through the Agent Client Protocol

Console does not invent an agent protocol. It acts as an **ACP client** [R12]. ACP standardizes editor↔agent communication; it is JSON-RPC over stdio for local agents and has official SDKs including Rust [R12].

```text
Agent Surface ── subscribes ──▶ AgentRun (resource, daemon-owned)
                                    │ ACP client (Rust SDK) over stdio
                                    ▼
                         Agent subprocess (any ACP agent)
                          e.g. claude-agent-acp, Gemini CLI, …
                                    │ calls back into Console:
          ┌─────────────────────────┼────────────────────────────┐
  session/request_permission   fs/read|write_text_file      terminal/create|output|kill|…
          ▼                         ▼                            ▼
  Console Permission Broker  → policy + UI approval → real TerminalSessions visible to the user
```

ACP's agent-side methods include `initialize`, `session/new`, `session/prompt`, and the `session/cancel` notification. Client-side methods include `session/request_permission` plus optional `fs/*` and `terminal/*` (`terminal/create`, `terminal/output`, `terminal/wait_for_exit`, `terminal/kill`, `terminal/release`) capabilities [R12]. This maps directly onto Console's model:

- `terminal/create` → a real Console terminal session and surface that the user can see, attach to, and inspect. Agents never get hidden shells.
- `session/request_permission` → the Console Permission Broker (policy plus approval UI).
- `fs/write_text_file` → a diff preview and an approval gate when policy requires it.
- `session/update` notifications → typed blocks (`AgentMessage`, `ToolCall`, `Diff`, plan).

An `AgentRun` is a resource, not a terminal session. It may create terminal sessions and tool executions, and all of them stay inspectable.

An `AgentRun` has an execution environment like a terminal session (§3.1). On Windows, an agent may run natively or inside a WSL2 distro. Terminals it creates through `terminal/create` default to the agent's own environment, and `fs/*` paths are interpreted in that environment and shown to the user with their environment tag.

**Console-specific extensions:** only where ACP lacks a capability, and then through ACP's extension mechanism with a documented namespace, never by forking the protocol.

## 9.3 Internal agent event model

Adapters normalize ACP updates into a small internal event set that drives blocks and storage:

`RunStarted/Completed/Failed/Canceled` · `Message{Started,Delta,Completed}` · `PlanUpdated` · `ToolCall{Proposed,PermissionRequested,PermissionResolved,Started,Output,Completed}` · `FileChange{Proposed,Applied,Rejected}` · `TerminalSession{Created,Released}`.

Unknown provider events are kept as opaque diagnostic payloads.

## 9.4 Claude integration

Claude is integrated through the community-maintained ACP adapter for the Claude Agent SDK (`claude-agent-acp`, originally built by Zed) [R15]. That adapter runs as an agent subprocess like any other ACP agent. The Agent SDK itself is available for TypeScript and Python [R6], so this keeps a non-Rust runtime out of the Console core. Console will not depend on a community Rust wrapper of the SDK.

**Required controls (all agents):**

- Explicit enablement per agent; agent binaries are user-installed or installed with consent, with versions pinned and shown.
- Credentials in OS secret storage (Keychain / Secret Service / Credential Manager). Credentials are passed only to the agent process that needs them and never added to user shells.
- Permission policy per workspace: *ask* (default) / *allow for this run* / *always allow tool X in this workspace*. File writes and command execution are *ask* by default.
- The UI shows agent identity, cwd, active tools, child sessions, and token/cost usage when the agent reports it.
- Pause/cancel (`session/cancel`), inspect every created terminal, and approve diffs before writes.
- Swapping providers MUST NOT change Surface, Block, or Workspace schemas.
- Local event history persists independently of provider-side session continuation. Resume is offered only when the agent advertises `session/load`.

## 9.5 Extension system strategy

- **Phase 1 (v1):** internal extension interfaces only, plus the external protocols CROP (§8.2) and ACP (§9.2). Together these cover most integration needs without an in-process plugin model.
- **Phase 2:** versioned out-of-process extension API for trusted, user-installed helpers.
- **Later:** sandboxed WASM for pure transforms and typed renderers, with capability-scoped interfaces.

No in-process native plugin ABI until performance, stability, and security needs justify it. Terminal output can never cause extension code to run.

---

# 10. Persistence, storage, history, and recovery

## 10.1 Storage classes

| Class | Data | Location | Retention |
|---|---|---|---|
| Metadata DB | Workspaces, views, layouts, surfaces, launch specs, resource records, permissions | SQLite (WAL) | Durable |
| Session runtime | PTY handles, child processes, live VT state | Daemon memory | Daemon lifetime |
| Content | Block envelopes (SQLite) + text/style chunks (files) | App data dir | Per §5.6 budgets |
| Assets | Images, CROP binaries | Content-addressed files | Quota + LRU; pinned items kept |
| Search index | Commands, output tokens, metadata | Rebuildable files | Rebuildable; may be deleted at any time |
| Diagnostics | Metrics, bounded logs | App log dir | 7 days / 50 MB *(tunable)* |

SQLite holds relational metadata and small records. Large content chunks and binaries live as files, written by atomic publish (write to temp file, fsync, rename) **before** the metadata row that references them is committed. Metadata therefore never points to a missing blob; orphaned blobs are collected at startup.

**Platform locations and file semantics:**

| | Windows | macOS | Linux |
|---|---|---|---|
| Config | `%APPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_CONFIG_HOME/console/` |
| Data (DB, content, assets) | `%LOCALAPPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_DATA_HOME/console/` |
| Logs | `%LOCALAPPDATA%\Console\logs\` | `~/Library/Logs/Console/` | `$XDG_STATE_HOME/console/` |
| Runtime (sockets, locks) | named objects (§6.5, §6.7) | per-user `0700` directory | `$XDG_RUNTIME_DIR/console/` |
| Atomic publish | `MoveFileExW(MOVEFILE_REPLACE_EXISTING \| MOVEFILE_WRITE_THROUGH)` after `FlushFileBuffers` | `fsync`/`F_FULLFSYNC` + `rename` | `fsync` + `rename` + directory `fsync` |
| User-only permissions | DACL owned by and granting access only to the user | mode `0600`/`0700` | mode `0600`/`0700` |

- The store always lives on the host filesystem, never inside a WSL2 distro, and is never accessed over `\\wsl.localhost`.
- On Windows, renames and deletes can fail transiently with sharing violations caused by antivirus scanners, indexers, or backup agents. Store operations MUST retry these with bounded backoff, and the installer SHOULD offer to exclude the data directory from Windows Search indexing. Performance gates (§2.4) run with Microsoft Defender real-time protection **enabled**, since that is what users have.
- Paths in the store use `EnvPath` (§3.4) and are long-path safe on Windows (paths beyond `MAX_PATH` are supported through the application manifest's long-path awareness and `\\?\` prefixes where APIs need them).

## 10.2 Event and snapshot model

- The daemon applies domain mutations in one serialized order per document and per workspace.
- Metadata mutations are transactions with schema version and revision.
- Content is flushed in chunks every 1 s or 256 KB *(tunable)*, whichever comes first. A crash loses at most the unflushed tail.
- Clients reconnect using a sequence watermark (§6.5).
- Schema migrations take a backup copy of the DB first, run in a transaction, and are tested forward from every released schema version. Downgrade is supported by restoring the backup, not by reverse migrations.

## 10.3 Restore after reboot or daemon loss

On daemon start, Console reconstructs workspaces, views, and surfaces from the store. For each surface whose session no longer exists:

- History is shown up to the last flushed chunk, followed by a divider: *"Session ended — system restart"* (or *"— engine stopped"*, or, for WSL2 sessions, *"— WSL stopped"*).
- *Restart* starts a new session from the Launch Spec, using the last reported cwd (OSC 7, or OSC 9;9) for plain shells, in the same execution environment. If a WSL2 distro no longer exists, *Restart* explains this and offers to choose another environment.
- **Auto-restart** is an opt-in, per-surface setting, and is never the default, because re-running commands on login can have side effects. Auto-restart of a non-shell command shows the command in the setting UI.
- Console MUST NOT present a restarted process as the same session.

## 10.4 Privacy and search

History, output, prompts, paths, and agent events can contain secrets.

- **Default:** history is persisted to disk within budgets, because J1 needs it. Users can choose a global or per-workspace *memory-only* mode, and per-surface *ephemeral* mode (nothing written to disk, not indexed).
- Configurable retention by size and age, plus explicit clear actions (§4.5).
- Deletion removes content from the search index in the same operation. Search never returns deleted or ephemeral content.
- Telemetry and crash reporting are off by default and opt-in. Shell output and project content are never uploaded.
- Secret redaction in logs and exports is defense in depth and is never claimed to be complete.
- Data files are created with user-only permissions. Encryption at rest beyond OS disk encryption is a P2 option. A user-permission SQLite file is not described as encrypted.

## 10.5 Configuration (new)

- Global settings in a TOML file in the platform config directory, hot-reloaded. The settings UI edits the same file and preserves comments where practical.
- Workspace settings are stored in the metadata DB and can be exported/imported as TOML.
- Profiles define an execution environment, a shell, args, environment, and theme; surfaces reference a profile at creation. Console **auto-detects** profiles on first run and on demand. On Windows it detects PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2, and every installed WSL2 distribution. On Linux and macOS it detects the login shell plus installed bash, zsh, fish, and pwsh. The default profile is the user's login shell on Linux and macOS. On Windows it is PowerShell 7 if installed, otherwise Windows PowerShell, and users can make a WSL2 distro the default.
- The same configuration file works on every platform. Platform-specific values use explicit sections (e.g., `[platform.windows]`) rather than separate files, so a settings file synced between machines stays valid.
- Keymaps are a separate TOML file using GPUI action names.
- Invalid configuration never prevents startup: Console reports the error and uses the last valid values.

---

# 11. Cross-platform strategy

*Change from 1.1:* 1.1 staged platforms (macOS first, Linux GUI by beta, Windows after beta). 1.2 makes **Windows, Linux, and macOS equal tier-1 targets from M0**, with Windows as the primary development host and WSL2 as a first-class session environment.

GPUI ships on macOS, Windows, and Linux in Zed [R5], which lowers the frontend cost of breadth. The remaining platform cost is mostly in PTY, process, and daemon semantics, and Console pays it up front instead of deferring it.

| Platform | Execution | IPC | Frontend | Tier |
|---|---|---|---|---|
| Windows 10 22H2+ / Windows 11 (x64, ARM64) | ConPTY (pinned side-by-side build), Job Objects | Named pipes | GPUI / DirectX 11 + DirectWrite | **Tier 1** from M0 |
| Linux (x64, ARM64; glibc) | POSIX PTY, process groups, systemd user units | Unix sockets | GPUI / Vulkan; Wayland and X11 | **Tier 1** from M0 |
| macOS 13+ (Apple silicon, x64) | POSIX PTY, process groups | Unix sockets | GPUI / Metal | **Tier 1** from M0 |
| WSL2 (on a tier-1 Windows host) | Linux PTY via `console-wsl-host` (§6.8) | Host's stdio channel | Rendered by the Windows GUI | **Tier 1 session environment** from M1 |
| Remote SSH | Standard `ssh` in a PTY (OpenSSH on all three; `ssh.exe` on Windows) | — | Terminal surface | Supported from M1 |
| Remote daemon | Authenticated client/server | — | Same surface model | P2 |

Minimum OS versions are starting points, to be confirmed against GPUI's and ConPTY's requirements in M0 and recorded in ADR-012.

## 11.1 Platform parity rules (normative)

1. **Same feature set.** Every P0/P1 requirement in §15 applies to all three platforms. A requirement may have a platform-specific *mechanism* (§6.5, §6.6, §10.1), but not a platform-specific *absence*. Exceptions MUST be listed in §11.5 with a reason and an owner.
2. **Same gates.** Performance metrics (§2.4), the compatibility matrix (§14.2), and the acceptance scenarios (§17) run on all three platforms in CI. A milestone exits only when its criteria pass on all three.
3. **No "port later".** New platform-touching code (PTY, process, IPC, paths, filesystem, input, clipboard, notifications) lands with implementations for all three platforms in the same change, or behind a feature flag that is off everywhere until it does.
4. **Platform code is contained.** OS-specific code lives only in the adapter crates (`console-pty`, `console-platform`, `console-wsl`) and in GPUI. `#[cfg(windows)]` / `#[cfg(unix)]` outside those crates fails review unless an ADR allows it.
5. **Shells are not tied to platforms.** Any shell can run on any platform where it exists (pwsh on Linux, bash on Windows via MSYS2 or WSL2). Integration scripts are per shell, not per OS.

## 11.2 Windows specifics

- **Pseudoconsole:** a pinned side-by-side ConPTY build (§5.3), loaded from Console's versioned install directory. Inbox ConPTY is a supported fallback with known limitations listed in the compatibility matrix.
- **Process containment:** one Job Object per session; the daemon outside any closable job (§6.7).
- **Console host interaction:** native console programs that use the legacy console API (rather than VT) are supported through ConPTY's translation. Programs that read the console buffer directly are a known compatibility class, tested in §14.2.
- **Elevation:** Console never runs elevated, and an elevated process cannot be attached to a non-elevated daemon. A profile can be marked "Run as administrator"; it then runs as a separate elevated session through a separate, elevated `consoled` instance, with its own pipe and its own store. It is visually distinct and does not share history with the non-elevated daemon. (P1; the security review in M5 covers this.)
- **Signing:** binaries are Authenticode-signed; SmartScreen reputation is part of release readiness.

## 11.3 Paths and execution environments

Paths are the most common source of cross-platform bugs, and Console is the first place where Windows paths and WSL2 paths meet. Rules:

- Paths crossing component boundaries are `EnvPath` (§3.4), never strings. Display, comparison, and storage are environment-aware: Windows paths compare case-insensitively, POSIX paths case-sensitively.
- **Translation** between environments is explicit and happens only at user-visible boundaries: opening a link, dropping a file onto a surface, "open in new surface here", or applying a workspace root to a session in another environment. Windows → WSL2 uses the `/mnt/<drive>/…` mapping (or the distro's configured automount root). WSL2 → Windows uses `\\wsl.localhost\<distro>\…`. The `wslpath` rules apply, and the translation runs in the session host, not by string rewriting in the GUI.
- OSC 7 / OSC 8 `file://` URIs from WSL2 sessions carry the distro's hostname. Console resolves them as paths inside that distro, not as host paths.
- Drag-and-drop of files onto a terminal inserts the path in the **target session's** syntax, quoted for that shell.
- A workspace root may be a Windows path or a WSL2 path. New surfaces default to the environment of the root they are created from.
- Performance note shown in the UI: tools in a WSL2 session that work on `/mnt/c/…` (or Windows tools working on `\\wsl.localhost\…`) cross the VM file-sharing boundary and are much slower than native filesystem access. Console shows a one-time hint when a workspace root and its sessions are in different environments; it never moves files.

## 11.4 Development environment (normative for contributors)

Development happens primarily on Windows, so the codebase MUST be fully buildable, testable, and debuggable on Windows **natively**, without WSL2, MSYS2, or Git Bash. The same holds for Linux and macOS.

- **One build entry point:** `cargo build` / `cargo test` work on all three platforms with only the Rust toolchain plus each platform's standard native toolchain (MSVC Build Tools on Windows, Xcode Command Line Tools on macOS, a C toolchain on Linux). Additional tools (e.g., Zig if libghostty-vt is chosen; `protoc` if not vendored) are installed by a single cross-platform bootstrap command.
- **Automation in Rust:** build, codegen, packaging, and CI helper tasks are `cargo xtask` subcommands written in Rust. No Bash, PowerShell, or Make scripts are required for development. Platform scripts may exist only as thin wrappers around `cargo xtask`.
- **Targets:** `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`; plus `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` for `console-wsl-host`.
- **Building the WSL host on Windows:** `cargo xtask wsl-host` cross-compiles the musl binary from Windows (e.g., with `cargo-zigbuild`, or via a WSL2 distro if available) and places it where a Windows dev build of the daemon finds it. Developers without WSL2 can build and test everything except WSL2 integration tests.
- **Repository hygiene:**
  - `.gitattributes` fixes line endings: `* text=auto eol=lf` by default; shell-integration scripts and test fixtures that must be byte-exact are `-text` or explicit `eol=lf`; Windows-only scripts that require CRLF are explicit `eol=crlf`. Builds and tests never depend on the contributor's `core.autocrlf`.
  - No symlinks in the repository (they are not reliably checked out on Windows). No file names that differ only in case, and no names that are reserved on Windows (`con`, `aux`, `nul`, …). A CI check enforces this.
  - Path lengths stay short enough to build under default Windows settings; the build does not require enabling long paths system-wide.
- **Tests are platform-neutral by default.** Tests that need a POSIX shell, a specific PowerShell version, or WSL2 declare that requirement and are *skipped with a visible reason* when it is missing — never silently passed. A `cargo xtask test --all-envs` run on a fully provisioned machine runs everything.
- **Debugging:** the daemon and GUI can run in the foreground from an IDE (`consoled --foreground --channel dev`), so developers on any OS can attach a debugger without the autostart path. Dev builds use their own release channel, socket/pipe names, and data directory, so they never touch an installed Console's sessions.
- **CI:** every pull request runs build, lint, unit, integration, and PTY tests on Windows, Linux, and macOS, plus WSL2 integration tests on a Windows runner that has WSL2. Hosted CI runners may not support WSL2 (nested virtualization), so this may require self-hosted runners; that is decided in M0.

## 11.5 Accepted platform differences

Differences in mechanism that are by design and do not violate P-11:

| Area | Difference | Reason |
|---|---|---|
| Logout | Windows sign-out always ends sessions; Linux depends on logind policy | OS policy (§6.7) |
| cmd.exe integration | No exit codes in command blocks | cmd cannot report the previous exit code [R20] |
| Native Windows fidelity | Sequences that do not survive the pinned ConPTY are listed as limitations | ConPTY is not byte-transparent (§5.3) |
| WSL2 lifetime | WSL2 sessions end with the WSL VM | VM lifecycle is controlled by Windows (§6.8) |
| Linux PRIMARY selection | Middle-click paste only on Linux | Platform convention |

Every other difference is a bug.

---

# 12. Rust workspace and module boundaries

Start with fewer physical crates if it speeds development. What matters is the **dependency direction**, enforced in CI (e.g., `cargo deny` bans plus a crate-graph check).

```text
console/
├── apps/
│   ├── console/               # GPUI app + CLI subcommands
│   ├── consoled/              # daemon
│   └── console-wsl-host/      # Linux (musl) session host for WSL2 (§6.8)
├── crates/
│   ├── console-domain/        # IDs, entities, invariants, events, ExecEnv/EnvPath (no I/O)
│   ├── console-protocol/      # protobuf schema, framing, version negotiation, local endpoint abstraction
│   ├── console-platform/      # OS adapters: dirs, env capture, IPC endpoints, notifications, file semantics
│   ├── console-pty/           # PTY (POSIX) / ConPTY (Windows) + containment and signals (+ pty-holder if chosen)
│   ├── console-wsl/           # daemon side of WSL2: discovery, host install/launch, channel, path translation
│   ├── console-terminal/      # adapter over the chosen VT library
│   ├── console-blocks/        # block document, segmentation state machine
│   ├── console-store/         # SQLite, chunks, assets, index
│   ├── console-mux/           # resource manager, input ordering, scheduling, subscriptions
│   ├── console-shell/         # integration scripts + injection
│   ├── console-ui/            # GPUI views, sidebar, docking, palette
│   ├── console-render/        # height index, virtualization, text/image rendering
│   └── console-integrations/  # CROP server, ACP client (later)
├── xtask/                     # cargo xtask: build, codegen, packaging, CI helpers (Rust only; §11.4)
├── integration-tests/  benchmarks/  fixtures/
└── docs/ (architecture/, decisions/, protocols/, product/, platforms/)
```

```text
console-domain ← console-protocol
      ↑                 ↑
platform · pty · wsl · terminal · blocks · store · mux · shell · integrations   (daemon side; no GPUI)
      ↑
apps/consoled

apps/console-wsl-host → console-domain, console-protocol (subset), console-pty (unix), console-shell

console-ui · console-render → console-protocol (+ domain types)   (GUI side; no PTY access)
```

The domain and protocol crates MUST NOT depend on GPUI. UI crates MUST NOT touch PTY handles or VT-library internals. Domain, protocol, blocks, and mux crates MUST NOT contain `#[cfg(target_os)]`-gated logic (§11.1 rule 4). `console-wsl-host` must stay small and dependency-light: it is copied into user distros and must start fast.

## 12.1 Candidate dependencies (evaluate; record choices as ADRs)

- **VT state:** compare
  - **libghostty-vt** (MIT, C ABI declared stable at 1.0 on 6 Nov 2026 [R11]; building it needs a Zig toolchain, which adds a build dependency; Rust bindings exist);
  - **alacritty_terminal** (used by Zed's terminal [R8]);
  - **vte** parser plus custom state.

  Criteria: compatibility test pass rate (§14.2), ability to create many lightweight instances (one per active region), reflow quality, kitty keyboard/graphics support, license, build complexity, and **building cleanly on Windows (MSVC), Linux, and macOS from the same command**, plus the musl targets for the WSL host.
- **Async runtime:** Tokio in the daemon (including its Windows named-pipe support); GPUI's executor in the app.
- **PTY:** `portable-pty` (supports ConPTY and POSIX PTYs) or direct `rustix`/`nix` + `windows`-crate ConPTY bindings. Evaluated for maintenance, signal handling, support for loading a side-by-side `conpty.dll`, and Job Object control.
- **Windows APIs:** the `windows`/`windows-sys` crates.
- **Storage:** `rusqlite` (bundled SQLite) + plain files.
- **IPC:** `prost` (§6.5).
- **Agents:** `agent-client-protocol` crate (M6).
- **Accessibility:** AccessKit through GPUI.
- **Tracing:** `tracing` + Tracy/perf integration for frame and IPC timing.
- **UI:** GPUI pinned to an upstream revision.

## 12.2 Licensing

Console's own license is an open product decision (§24). Warp's client is AGPL-3.0, with only its UI framework crates (`warpui_core`, `warpui`) under MIT [R7]. Console MUST NOT copy AGPL code unless Console itself adopts a compatible license. Studying published architecture does not require copying code. Every dependency is checked with `cargo deny` against an allowlist. The bundled ConPTY build comes from the Windows Terminal project (MIT); its license notice ships with Console.

---

# 13. Security model

## 13.1 Trust zones

| Zone | Trust | Notes |
|---|---|---|
| GUI user actions | Trusted (user intent) | |
| Daemon and IPC | Trusted local service | Same-UID (POSIX) / same-SID (Windows) peers only |
| WSL session host | Trusted relay, inside a user-writable environment | Checksum-verified before every start; reached only through inherited stdio; anything it reports from the distro is treated like PTY output (untrusted) |
| PTY output | **Untrusted**, even when local | Any program can emit any bytes |
| Shell-integration markers | Presentation-only; `Verified` only with session nonce | Never a privilege channel (§5.4) |
| CROP producers | Capability-scoped (session token) | Local only |
| Agents (ACP) | Untrusted executors behind the Permission Broker | |
| Remote hosts | Untrusted streams | No file-based graphics, no CROP |

## 13.2 Required defenses

- **No echo-back of terminal-settable strings:** title reporting (CSI 21t / 20t) is disabled. Console MUST NOT answer queries in ways that reflect attacker-controlled text into the input stream. (This is a classic escape-injection vector.)
- **Clipboard:** OSC 52 *write* requires the per-workspace setting *(default: ask once per session)*. OSC 52 *read* is denied by default.
- **Paste:** strip ESC sequences matching the bracketed-paste end marker from pasted text, and strip other C0/C1 controls except tab/newline *(setting)*.
- **Links:** OSC 8 and detected URLs open only on user action, the target is shown on hover, and only `http`, `https`, `file` (local sessions), and `mailto` open without a confirmation prompt.
- **Graphics/CROP/markers:** strict size and time limits (§5.4, §8); fuzzed decoders.
- Escape sequences can never open local files, run commands, or invoke UI actions.
- **IPC:** peer identity check (UID on POSIX, token SID on Windows); socket directory `0700` or a pipe DACL restricted to the user; remote pipe clients rejected; first-instance creation so another process cannot squat the pipe name; CROP tokens per session; protocol validation with typed errors.
- **Windows DLL loading:** the side-by-side ConPTY DLL and every other DLL load from the install directory or System32 only (`SetDefaultDllDirectories`), never from the current directory or `PATH`.
- **Agents:** Permission Broker with audit log; agent-created terminals are visible; no secrets in shell environments.
- **Logs and crash reports:** redaction of known token formats, no output content unless the user attaches it explicitly.
- **Supply chain:** `cargo deny` (licenses, advisories), pinned GPUI, pinned ConPTY build, reproducible release builds on all three platforms, signed binaries (Authenticode on Windows; Developer ID signing plus notarization on macOS; signed packages/checksums on Linux), signed updates.

**Default:** a feature that cannot establish a safe trust boundary stays disabled until it can.

---

# 14. Testing and quality strategy

## 14.1 Automated test layers

- **Domain:** layout invariants, lifecycle and reference rules (§3.2), ID handling, migrations.
- **Property-based:** split-tree normalization, undo/redo, segmentation state machine under random marker/byte interleavings, reconnect delta correctness.
- **Fuzzing:** VT parser input, OSC 133/7/Console OSC, kitty graphics APC, CROP JSON, protobuf frames (`cargo-fuzz`, run continuously).
- **PTY integration:** real Bash/Zsh/Fish, signals, resize, prompt lifecycle, mixed stdout/stderr, `printf` without newline, `clear`, background-job output. On Windows: PowerShell 7, Windows PowerShell 5.1, cmd, and Git Bash through ConPTY, with Ctrl-C delivery, `CTRL_CLOSE_EVENT` handling, and Job Object termination. In WSL2: the POSIX suite through the session host.
- **Multiplexer:** attach/detach, simultaneous input, GUI hard kill (`kill -9` / `TerminateProcess`), daemon restart, version-skew handshake, flood fairness (M-06).
- **Platform adapters:** contract tests that every `console-platform` and `console-pty` implementation must pass (same test code, run on each OS): endpoint access control, peer rejection, atomic publish under crash, path round-trips, environment capture, termination escalation.
- **Rendering:** golden-image tests across fonts, DPI, themes, wide/combining glyphs, and images, per GPUI backend (Metal, Vulkan, DirectX 11). Each platform has its own reference images; cross-platform comparisons are not used.
- **UX:** docking targets, keyboard-only flows, lifecycle dialogs (§4.5).
- **Storage:** large histories, quota pruning, kill -9 during writes (no dangling references), migration from every prior schema.
- **Accessibility:** automated AccessKit tree assertions on all three platforms; manual VoiceOver, Narrator/NVDA, and Orca passes per milestone.
- **ACP contract tests (M6):** ordering, cancellation, permission approve/deny, agent crash.
- **Performance gates:** M-01…M-08 benchmarks in CI on fixed reference hardware **for each of Windows, Linux, and macOS**, plus the † metrics for WSL2 sessions, with per-platform regression thresholds (§2.4).

## 14.2 Compatibility matrix

Before calling the terminal reliable, validate manually and automatically. Every row runs on **each platform where it applies**, and results are recorded per platform (and, for Windows, per ConPTY build: pinned vs inbox):

- Bash, Zsh, Fish interactive shells, with and without integration; nested shells; `ssh` to a host with and without integration.
- **Windows native:** PowerShell 7 and Windows PowerShell 5.1 (with PSReadLine), cmd, Git Bash/MSYS2; `ssh.exe`; `wsl.exe` launched *from* a native shell; legacy console-API programs (full-screen tools built on the Win32 console API rather than VT, `choice`, programs that read the console buffer); programs that change the code page.
- **WSL2:** at least Ubuntu LTS and one other distribution (e.g., Debian or Fedora), with bash, zsh, and fish; session-host mode and `wsl.exe` fallback mode; paths on `/mnt/c` and in the distro; `wsl --shutdown` during running sessions.
- **pwsh on Linux and macOS**, to keep integration per shell rather than per OS.
- `vim`/`nvim`, `less`, `top`/`htop`/`btop`, `tmux` inside Console, `fzf`, `git` pagers, REPLs (python, node) — on Linux, macOS, and WSL2, and natively on Windows where Windows builds exist (`nvim`, `fzf`, `git`, python, node, `btop`).
- Unicode: combining marks, emoji ZWJ sequences, East Asian wide characters, IME (Japanese, Chinese, Korean) on each platform's input framework (TSF, macOS input sources, IBus/Fcitx); AltGr layouts (e.g., German, Polish, Swedish) on Windows and Linux.
- SGR including 24-bit color, cursor movement, scroll regions, alt screen, DEC 2026 synchronized output.
- Bracketed paste, application keypad/cursor, modifyOtherKeys, kitty keyboard protocol, mouse modes, focus events.
- OSC 8 hyperlinks, titles, OSC 52 policy, OSC 9/777 notifications, OSC 9;4 progress.
- `TERM`/terminfo behavior locally and over SSH; capability queries (DA1/DA2, XTVERSION, DECRQM).
- Resize with multiple attachments of different sizes.
- Floods, repeated clears, rapid alt-screen toggles.
- An external conformance suite (e.g., `vttest`, and esctest where applicable). Results are recorded per VT-library candidate.

## 14.3 Architecture validation spikes (gating)

All spikes run on Windows, Linux, and macOS unless stated otherwise. A spike passes only when it passes on all three.

**Spike A — Block-first shell correctness:** zsh/bash/fish boundaries, PowerShell and cmd boundaries on Windows, cursor-up redraws inside a block (progress bars), output without newline, exit statuses, `clear`, background-job output, nested shell via `aid`, Neovim in the alt screen. No reconstruction of commands from visible text.

**Spike B — Stress and virtualization:** 10,000 blocks and 1M lines; M-04 and M-08 met; no full-history layout pass per frame; windowed subscriptions keep IPC volume flat during floods (M-06).

**Spike C — Persistent multiplexer:** a shell survives GUI exit and a GUI hard kill; two clients reattach; simultaneous input is serialized; sizing follows §6.3; no unintended process termination. On Windows, this includes a GUI launched from inside a kill-on-close Job Object (e.g., from an IDE or another terminal): the daemon and sessions must survive that job closing.

**Spike D — Session survival across daemon replacement:** implement handle-handoff (a) and PTY-holder (b) prototypes on **all three platforms**, including ConPTY sessions on Windows. Measure the added latency (must stay within M-03), process overhead, and code complexity. Verify that an upgrade keeps 20 busy sessions alive on each platform, including WSL2 sessions on Windows. The decision is recorded as ADR-009; a candidate that works on only some platforms is rejected unless the ADR justifies a per-platform mechanism.

**Spike E — Windows terminal fidelity and WSL2 (new):** (1) Run the Spike A suite through the pinned side-by-side ConPTY build and through inbox ConPTY, and record which sequences (OSC 133/7/9;9, the Console-private OSC, kitty graphics APC and keyboard protocol, DEC 2026, OSC 52) arrive intact and in order. (2) Build the WSL session host and compare it with plain `wsl.exe` under ConPTY on fidelity, M-02/M-06 latency and throughput, CROP, and lifecycle (`wsl --shutdown`, distro idle). (3) Confirm environment/nonce passing and path translation. The decisions are recorded as ADR-013 (WSL session hosting) and in the Windows section of the compatibility matrix.

If a spike fails, revise the implementation **without** abandoning the structured-content-first vision, and record the trade-off in an ADR.

---

# 15. Feature requirements and prioritization

**P0** = first usable product (end of M3), **P1** = public beta (M5), **P2** = later. IDs from 1.0 are kept for traceability. **Every priority applies equally to Windows, Linux, and macOS** (§11.1); a requirement is met only when it is verified on all three.

| ID | Requirement | Priority | Verified by |
|---|---|---|---|
| F-001 | Launch a shell in a terminal surface from a profile | P0 | Scenario A |
| F-002 | Daemon-managed PTY sessions (§6) | P0 | Spike C |
| F-003 | GUI exit/crash and reopen reconnects to running sessions | P0 | Scenario C |
| F-004 | Sidebar workspace/view hierarchy | P0 | UX tests |
| F-005 | One-surface view with no tab bar | P0 | Scenario A |
| F-006 | Split layouts, resize, focus navigation (keyboard + mouse) | P0 | UX tests |
| F-007 | Block document with command/output structure when integrated; GenericOutput otherwise | P0 | Spike A |
| F-008 | Alt-screen TUI support (§5.7) | P0 | Scenario E |
| F-009 | Command palette and full keyboard navigation | P0 | UX tests |
| F-010 | Automatic layout persistence | P0 | Storage tests |
| F-011 | Lifecycle actions per §4.5 | P0 | Scenario D |
| F-012 | Search within the current surface (incl. off-screen history) | P0 | Integration tests |
| F-013 | Drag-and-drop docking with live preview | P1 | Scenario B |
| F-014 | Layout presets (§4.4 semantics) | P1 | UX tests |
| F-015 | Resource manager (all sessions incl. detached) | P1 | UX tests |
| F-016 | Multiple windows and attachments (§6.3) | P1 | Scenario H |
| F-017 | Block actions: copy, rerun, bookmark, collapse, export | P1 | UX tests |
| F-018 | Rich output: image, table, text blocks via CROP and `console show` | P1 | Scenario G |
| F-019 | Kitty graphics protocol (§8.1) | P1 | Compatibility matrix |
| F-020 | Themes, fonts, keymap customization (§10.5) | P1 | — |
| F-021 | Retention policies, persisted history, cross-surface indexed search | P1 | Storage tests |
| F-022 | SSH inside terminal surfaces, incl. remote integration markers | P0 | Scenario L |
| F-023 | ACP client and native agent surface | P2 | Scenario I |
| F-024 | Claude via ACP adapter | P2 | Scenario I |
| F-025 | Notebook surface type | P2 | — |
| F-026 | Remote daemon attachment | P2 | — |
| F-027 | Public extension SDK / marketplace | P2 | — |
| F-028 | Collaborative shared workspaces | P2 (exploratory) | — |
| F-029 | Automatic shell-integration injection for bash/zsh/fish and PowerShell (7.x and 5.1), with opt-out; cmd prompt-level integration (§5.4) | P0 | Spike A |
| F-030 | Daemon autostart, detachment, idle exit (§6.7) | P0 | Spike C |
| F-031 | App update never terminates sessions without consent; previous protocol major supported (§6.7) | P0 | Scenario J |
| F-032 | Live daemon upgrade preserving sessions (mechanism per Spike D) | P1 | Scenario J |
| F-033 | Activity badges and notifications (§4.8) | P1 | UX tests |
| F-034 | Kitty keyboard protocol and modifyOtherKeys | P1 | Compatibility matrix |
| F-035 | Restore after reboot with explicit/opt-in restart (§10.3) | P1 | Scenario K |
| F-036 | Accessibility baseline (§7.5) | P1 | A11y tests |
| F-037 | CLI: `ls`, `open`, `show`, `daemon status/stop` | P1 | Integration tests |
| F-038 | Chart and diff blocks | P2 | — |
| F-039 | Daemon-crash session survival | P2 (P1 if Spike D selects PTY holders) | Spike D |
| F-040 | Native Windows sessions via pinned side-by-side ConPTY, Job Object containment, named-pipe IPC | P0 | Spikes A, C, E |
| F-041 | Tier-1 parity: all P0/P1 features verified on Windows, Linux, and macOS; CI and performance gates on all three | P0 | §11.1, CI |
| F-042 | WSL2 sessions with the same features and guarantees as native sessions, via the WSL session host (fallback: `wsl.exe` under ConPTY) (§6.8) | P0 | Spike E, Scenario N |
| F-043 | Profile auto-detection: shells on every OS, WSL2 distributions on Windows (§10.5) | P1 | Integration tests |
| F-044 | Environment-aware paths: translation for links, drag-and-drop, and roots between Windows and WSL2 (§11.3) | P1 | Scenario O |
| F-045 | CROP and `console show` inside WSL2 distributions | P1 | Scenario N |
| F-046 | Elevated ("Run as administrator") profiles on Windows, isolated from the non-elevated daemon (§11.2) | P1 | Security review |
| F-047 | Contributor workflow: native build/test on Windows, Linux, and macOS with `cargo` + `cargo xtask` only (§11.4) | P0 | CI |

---

# 16. Delivery plan and milestones

## Milestone 0 — Foundations and feasibility

**Deliverables:** repository with Windows-first contributor setup (§11.4: `cargo xtask`, `.gitattributes`, bootstrap command), CI on **Windows, Linux, and macOS** (plus a WSL2-capable Windows runner), lint/format, `cargo deny`, GPUI pinned skeleton running on all three backends, daemon skeleton with autostart and detachment on all three platforms, local-endpoint abstraction (Unix sockets and named pipes), protobuf handshake, benchmark harness on per-platform reference hardware, VT-library comparison (§12.1), GPUI accessibility check on all three platforms (§7.5), ConPTY build selection, first ADRs (incl. ADR-012).

**Exit criteria:** GUI and daemon communicate and reconnect to a toy resource on Windows, Linux, and macOS. Tests run headless on all three. Release builds are reproducible on all three. A fresh Windows machine with only the documented prerequisites can clone, build, test, and run a dev instance. The VT library ADR is accepted. The GPUI AccessKit status is confirmed per platform.

## Milestone 1 — Block-first terminal vertical slice

**Deliverables:** PTY spawn in the daemon (POSIX PTY and ConPTY), VT adapter, block document, segmentation with auto-injected integration (bash/zsh/fish/PowerShell, cmd prompt-level), per-block screens (§5.5), alt-screen context, GPU text rendering on all three backends, keyboard/paste/IME per platform, WSL session host and WSL2 profiles, Spike E.

**Exit criteria:** Spikes A and E pass. Neovim, less, and SSH work on all three platforms and in WSL2. PowerShell and cmd work natively on Windows. Without integration the experience stays usable.

## Milestone 2 — Persistence and multiplexer

**Deliverables:** windowed subscriptions, attach/detach, reconnect, metadata store, lifecycle actions, multi-client harness, version-skew handling, Spike D.

**Exit criteria:** Spike C passes on all three platforms. The GUI can exit or crash and reopen without killing a running command, in native and WSL2 sessions. Two clients see consistent state. The Spike D decision is recorded.

## Milestone 3 — Console workbench (P0 complete)

**Deliverables:** sidebar workspaces/views, split layouts, view restoration, palette, focus navigation, selection/copy, surface search.

**Exit criteria:** a realistic API server + tests + shell workflow can be created, closed, reopened, and restored without restarting processes, on each platform. On Windows, the same is true for a view that mixes PowerShell and WSL2 surfaces. All P0 requirements are met on all three platforms.

## Milestone 4 — Interactions and rich content

**Deliverables:** docking with preview, presets, resource manager, block actions, activity/notifications (native on each OS), CROP + `console show` (image/table/text) natively and inside WSL2, kitty graphics, retention and indexed search, accessibility baseline, live daemon upgrade, profile auto-detection, environment-aware paths.

**Exit criteria:** Spike B passes. One-pane and multi-pane workflows both feel first-class. Rich payloads are bounded and safe (fuzzing clean for 72 CPU-hours).

## Milestone 5 — Public beta

**Deliverables:** compatibility hardening, installers/updaters with versioned daemon binaries for all three platforms (Windows per-user installer, macOS signed and notarized app, Linux packages; ADR-014), opt-in crash diagnostics, settings UI, keymaps, reboot restore, elevated profiles on Windows, security review (external, covering all three platforms and the WSL session host), user documentation.

**Exit criteria:** compatibility and performance gates pass on all three platforms and for WSL2 sessions. Users recover from common failures without losing workspace structure. Known limitations are documented.

## Milestone 6 — Agentic Console (post-core)

**Deliverables:** AgentRun resource, ACP client, Permission Broker, agent surface, Claude via `claude-agent-acp`, diff review, links from tool calls to terminal sessions.

**Exit criteria:** agents add no dependency to core operation. Approvals, cancellation, and local data boundaries are enforced. At least two ACP agents pass the contract tests.

---

# 17. Acceptance scenarios

All scenarios are executed on Windows, Linux, and macOS; scenarios N and O are Windows-specific.

**A — Single terminal.** *Given* a fresh install, *when* the user launches Console, *then* a default workspace and view open with one terminal surface filling the content area, no split panes, and no tab bar, running the platform's default profile (§10.5). Shell integration is active (verified block boundaries) for bash, zsh, fish, or PowerShell.

**B — Multitasking.** *Given* three running sessions, *when* the user drags two surfaces into a split, *then* a live preview appears and the rearrangement completes with no process restart and no lost output. *Undo* restores the previous layout.

**C — Closing the app.** *Given* `cargo run` is active, *when* the user quits the GUI (or the GUI is killed), *then* `cargo run` keeps running. On reopen, Console reattaches to the same surface within M-05 and shows output produced while it was closed.

**D — Closing a view.** *Given* a view containing two running sessions, one of which is also placed in another view, *when* the user closes the view, *then* the dialog lists the exclusive session with *Keep running* / *Terminate* and lists the shared session as unaffected. *Keep running* leaves the exclusive session detached and visible in the resource manager.

**E — Neovim.** *Given* an integrated shell, *when* the user runs `nvim`, *then* the pane enters the alt-screen context with correct rendering, mouse, and keyboard. After exit, the timeline resumes with exactly one command block for `nvim` and no blocks for intermediate frames.

**F — Output without newline.** *Given* integration, *when* `printf hello` finishes, *then* `hello` is in the command's output block and the next prompt starts in a new block.

**G — Rich result.** *Given* a local tool runs `console show results.csv`, *when* the payload validates, *then* a table block renders under that command with sortable columns, and export and search use its fallback text. *Given* an invalid or oversized payload, an `Error` block appears; the client does not crash and the producer gains no privileges.

**H — Multiple clients.** *Given* a session attached in two windows, *when* both send input, *then* the daemon serializes it and both windows show identical terminal state. The PTY size follows the most recently focused typing window, and the other window letterboxes or clips.

**I — Coding agent (M6).** *Given* an ACP agent is enabled, *when* it requests a command or file write, *then* Console shows the request, applies policy (ask by default), runs approved commands in a visible terminal session, shows diffs before writing, records the run, and supports cancel.

**J — App update with running sessions (new).** *Given* five running sessions, *when* the user installs an update and relaunches, *then* no session is terminated without an explicit choice. With live upgrade (F-032) available, all five sessions continue under the new daemon.

**K — Reboot (new).** *Given* a workspace with three surfaces, *when* the machine reboots and Console starts, *then* the workspace, views, layouts, and history are restored. Each surface shows *"Session ended — system restart"* with a *Restart* action, and only surfaces with opt-in auto-restart start automatically.

**L — SSH and untrusted output (new).** *Given* an SSH session to a host with Console integration installed, *then* remote commands appear as blocks labeled unverified. *Given* the remote side prints a title-setting sequence followed by a title-report request, *then* Console does not inject the title into the input stream, and file-based kitty graphics from the remote side are rejected.

**M — Clear (new).** *Given* several finished blocks, *when* the user runs `clear` at the prompt (`Clear-Host`/`cls` on Windows), *then* the new prompt is at the top of the pane and earlier blocks remain reachable by scrolling up.

**N — WSL2 session (new in 1.2).** *Given* Windows with an Ubuntu WSL2 distribution, *when* the user opens the auto-detected "Ubuntu (WSL)" profile, *then* a terminal surface runs the distro user's default shell with verified block boundaries, the pane shows its WSL tag, and `console show results.csv` inside the distro renders a table block. *When* the user quits the GUI and reopens it, the session is still running. *When* the user runs `wsl --shutdown` from another surface, the WSL surface shows *"Session ended — WSL stopped"* with *Restart*, the native surfaces are unaffected, and the daemon keeps running.

**O — Mixed environments (new in 1.2).** *Given* a workspace with a Windows root `C:\src\app` and a view containing a PowerShell surface and a WSL2 bash surface, *when* the user drags a file from Explorer onto each surface, *then* the PowerShell surface receives `'C:\src\app\file.txt'` and the WSL2 surface receives `'/mnt/c/src/app/file.txt'`, each quoted for its shell. Ctrl+clicking an OSC 8 `file://` link printed in the WSL2 surface opens the file at its `\\wsl.localhost\…` location.

---

# 18. Architecture decision records (summary)

Each ADR lives in `docs/decisions/` with context, options, decision, consequences, and validation.

| ADR | Decision | Rejected alternative | Validation |
|---|---|---|---|
| 001 | Typed block documents are the primary content model; per-block VT screens; separate alt-screen context | One global historical VT grid with overlays | Spikes A, B |
| 002 | A daemon owns execution; the GUI only presents | GUI-owned PTYs | Spike C |
| 003 | Surface is persistent; pane is placement; resources are managed independently; no ref-count termination | Pane == process | Domain tests |
| 004 | Workspaces/views organize the sidebar; no tab bar | tmux-style session/window hierarchy | UX tests |
| 005 | GUI close is detach; termination is explicit (§4.5) | Kill on close | Scenarios C, D |
| 006 | Agents integrate via ACP as an ACP client | Bespoke agent adapter protocol | M6 contract tests |
| 007 | Performance gates are part of "done" | Optimize later | CI benchmarks |
| 008 | Shell integration: OSC 133/7 + nonce-authenticated Console OSC; automatic injection; markers are presentation-only | Opt-in only; markers as privileged channel | Spike A, Scenario L |
| 009 | Mechanism for daemon replacement without session loss | (to be decided: fd handoff vs PTY holders) | Spike D |
| 010 | Client↔daemon IPC: protobuf over UDS/named pipe with major/minor negotiation; CROP uses JSON | JSON everywhere; schemaless binary | M0 benchmark |
| 011 | VT library selection | (to be decided in M0) | §12.1 criteria |
| 012 | Windows, Linux, and macOS are equal tier-1 platforms from M0; Windows is the primary development host; platform code is confined to adapter crates | Staged rollout (macOS → Linux → Windows) as in 1.1 | CI on all three; §11.1 rules |
| 013 | WSL2 sessions run through a Linux session host inside the distro; `wsl.exe` under ConPTY is the fallback | `wsl.exe` under ConPTY only; GUI or daemon running inside WSLg | Spike E |
| 014 | Installation and update mechanism per platform that never force-closes running Console processes | Packaging/servicing modes that terminate app processes on update | Scenario J on each platform |
| 015 | Pinned side-by-side ConPTY build for native Windows sessions | Inbox ConPTY only; a Console fork of ConPTY | Spike E |

---

# 19. Key risks and mitigations

| Risk | Severity | Mitigation |
|---|---|---|
| Block segmentation conflicts with cursor-addressing programs | Critical | Per-block screens (§5.5), compatibility mode, compatibility matrix, Spike A |
| Updates or daemon crashes kill users' sessions | Critical | §6.7 versioned binaries, skew support, Spike D, Scenario J |
| Rich-output or escape-sequence abuse | Critical | Trust zones, no echo-back, presentation-only markers, limits, fuzzing (§13) |
| GPUI API churn or missing capabilities (accessibility, IME) | High | Pin, isolate, M0 verification, smoke tests |
| Memory growth from history/images | High | Budgets, windowed subscriptions, compaction, quotas |
| Cross-client resize/input confusion | High | Single size authority, visible indicator, Scenario H |
| VT library integration (FFI/Zig toolchain, per-region instances) | High | M0 comparison with explicit criteria; adapter crate isolates the choice |
| Linux desktop-environment scope teardown kills the daemon | Medium | systemd user unit launch, CI test on GNOME/KDE sessions |
| ConPTY reorders or drops sequences that segmentation depends on | Critical | Pinned side-by-side ConPTY (ADR-015), Spike E, per-build compatibility results; carry patches upstream if needed |
| Windows job-object teardown (IDE, launcher, terminal) kills the daemon | High | Breakaway creation flags, broker fallback, Spike C test from inside a kill-on-close job (§6.7) |
| WSL2 session host fails in some distros (musl/arch issues, locked-down distros, unusual init) | High | Static musl builds for x64/ARM64, checksum-verified install, `wsl.exe` fallback mode, matrix of ≥ 2 distros |
| Windows/WSL2 path confusion causes wrong-file actions | High | `EnvPath` type everywhere (§3.4), translation only at explicit boundaries, Scenario O |
| Antivirus/indexer file locking and scanning slows or breaks the store on Windows | Medium | Retry with backoff, gates run with Defender on, optional indexing exclusion (§10.1) |
| Windows-first development lets macOS/Linux regress (or vice versa) | High | P-11 parity rules, all-platform CI on every PR, per-platform performance baselines |
| Hosted CI lacks WSL2 support | Medium | Self-hosted Windows runner decided in M0 |
| Overbuilding agent infrastructure early | Medium | ACP reuse; deferred to M6 |
| License conflicts | High | Independent implementation, `cargo deny`, no AGPL code without license decision |
| Close vs terminate confusion | High | Single lifecycle table (§4.5), undo toast, resource manager |
| Cross-platform delays (parity makes every milestone larger) | High | Adapter-crate isolation, contract tests shared across OSes, Windows as the primary dev host so the hardest platform gets daily use; scope is cut by feature, never by platform |

---

# 20. Open engineering questions (resolve experimentally)

These are engineering decisions with measurable evaluation paths, not product questions.

1. Which VT library best fits per-region instances, reflow, and compatibility (§12.1)? → ADR-011, M0.
2. fd handoff vs PTY holders for daemon replacement? → ADR-009, Spike D.
3. Height-index structure and estimation accuracy under reflow (sum tree vs B-tree variant)? → Spike B.
4. Chunk size and compaction policy that balance memory, search, and selection fidelity? → Spike B.
5. Does protobuf meet M-03 for delta streams, or do hot messages need a custom encoding? → M0 benchmark.
6. Which kitty graphics placement semantics need special handling across block boundaries and scrolling? → M4.
7. What is the minimal CROP capability set for P2 interactive widgets? → before any widget work.
8. Should a native input editor be added later, and can it be added without regressing shell or TUI behavior? → post-beta research.
9. Which sequences survive the pinned ConPTY build intact and in order, and do any require carrying patches? → ADR-015, Spike E.
10. WSL session host vs `wsl.exe` under ConPTY: fidelity, latency, and lifecycle differences, and how to reconnect session hosts across a daemon upgrade? → ADR-013, Spikes D and E.
11. Windows installer technology that satisfies "never force-close running processes", per-user install, and signed updates? → ADR-014, before M5.
12. Is handle handoff for ConPTY sessions feasible at all, or does Windows force PTY holders? → Spike D.
13. Minimum supported OS versions per platform, given GPUI and ConPTY requirements? → ADR-012, M0.

*Resolved since 1.0:* marker authentication across SSH (§5.4 rules 1–2), reflow with different client sizes (§6.3, §5.5), and how presentation state is split between daemon and GUI. On the last point: layouts, pane scroll anchors, and follow-mode live in the daemon; focus, hover, and drag state live in the GUI window.

---

# 21. Implementation readiness checklist

- [ ] Rust toolchain and GPUI revision pinned; CI on Windows, Linux, and macOS on every PR, plus a WSL2-capable Windows runner.
- [ ] Windows-first contributor setup verified on a clean machine: bootstrap, `cargo build`, `cargo test`, `cargo xtask` (§11.4).
- [ ] `.gitattributes`, file-name, and symlink checks in CI.
- [ ] Local-endpoint abstraction with Unix-socket and named-pipe implementations and shared contract tests.
- [ ] ConPTY build selected and pinned (ADR-015); WSL session host prototype (Spike E).
- [ ] Domain ID types, lifecycle invariants (§3.2), and §4.5 semantics encoded as tests.
- [ ] Protobuf handshake, error model, and version negotiation drafted (ADR-010).
- [ ] Daemon autostart/detach/idle-exit prototype (§6.7).
- [ ] VT library comparison completed (ADR-011).
- [ ] Shell integration scripts for bash/zsh/fish/PowerShell (and cmd prompt) with nonce and injection (ADR-008).
- [ ] Per-block screen semantics prototyped, including `clear` and background output (§5.5).
- [ ] GPU render and flood benchmarks in CI.
- [ ] GPUI AccessKit status confirmed.
- [ ] Threat model for OSC, graphics, clipboard, IPC, CROP reviewed.
- [ ] Schema migration and backup/restore tests.
- [ ] Spikes A–E recorded, each with results for all three platforms.

---

# 22. Research references and standards

These sources describe **external projects and protocols**, not Console's capabilities. Checked 14 November 2026.

- **[R1] Warp — The Block Model Behind Warp's Agentic Development Environment** (29 Apr 2026): https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment — per-block grids, mutable grid vs flat storage, alt-screen beside the block list, sum-tree height index, rich blocks.
- **[R2] Warp — How Warp Works** (2021): https://www.warp.dev/blog/how-warp-works — original GPU architecture, shell hooks, input editor trade-offs.
- **[R3] VS Code — Terminal Shell Integration**: https://code.visualstudio.com/docs/terminal/shell-integration — OSC 133 usage and VS Code's own OSC 633 extensions.
- **[R4] kitty — Terminal Graphics Protocol**: https://sw.kovidgoyal.net/kitty/graphics-protocol/
- **[R5] Zed / GPUI**: https://github.com/zed-industries/zed/tree/main/crates/gpui ; Zed 1.0 announcement (29 Apr 2026): https://zed.dev/blog/zed-1-0
- **[R6] Anthropic — Agent SDK overview**: https://platform.claude.com/docs/en/agent-sdk/overview (also https://code.claude.com/docs/en/agent-sdk/overview) — TypeScript and Python SDKs.
- **[R7] Warp — open-source repository and licensing**: https://github.com/warpdotdev/warp — AGPL-3.0 client; `warpui_core`/`warpui` MIT.
- **[R8] Zed — terminal crate** (uses `alacritty_terminal`): https://github.com/zed-industries/zed/tree/main/crates/terminal
- **[R9] tmux — Getting Started**: https://github.com/tmux/tmux/wiki/Getting-Started
- **[R10] Semantic Prompts proposal (OSC 133, `aid`, prompt kinds)**: https://gitlab.freedesktop.org/Per_Bothner/specifications/blob/master/proposals/semantic-prompts.md
- **[R11] libghostty-vt** (1.0, stable C ABI, 6 Nov 2026): https://libghostty.tip.ghostty.org/
- **[R12] Agent Client Protocol**: https://agentclientprotocol.com/ ; protocol overview: https://agentclientprotocol.com/protocol/overview
- **[R13] kitty — Comprehensive keyboard handling protocol**: https://sw.kovidgoyal.net/kitty/keyboard-protocol/
- **[R14] XTerm Control Sequences** (DEC modes, OSC, mouse): https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
- **[R15] claude-agent-acp** (ACP adapter for the Claude Agent SDK): https://github.com/agentclientprotocol/claude-agent-acp
- **[R16] AccessKit**: https://accesskit.dev/
- **[R17] Warp — Bringing Warp to Windows: Eng Learnings**: https://www.warp.dev/blog/building-warp-on-windows — ConPTY not forwarding unrecognized DCS, OSC ordering issues, and Warp's ConPTY fork.
- **[R18] Windows Terminal release notes (v1.25.923.0)**: https://github.com/microsoft/terminal/releases — ConPTY re-syncs the cursor after passing through unknown DCS/APC/OSC sequences. Background on the ConPTY passthrough discussion: https://github.com/microsoft/terminal/issues/1173
- **[R19] Windows Terminal / OpenConsole source (ConPTY, OpenConsole, standalone `conpty.dll`)**: https://github.com/microsoft/terminal ; Microsoft — Creating a Pseudoconsole session: https://learn.microsoft.com/windows/console/creating-a-pseudoconsole-session
- **[R20] Windows Terminal — Shell integration** (OSC 133 for PowerShell, cmd `PROMPT`, bash): https://learn.microsoft.com/windows/terminal/tutorials/shell-integration
- **[R21] WSL — Working across Windows and Linux file systems (WSLENV, flags)**: https://learn.microsoft.com/windows/wsl/filesystems ; WSL interop: https://learn.microsoft.com/windows/wsl/interop
- **[R22] Zed — Windows progress report (DirectX 11 backend)**: https://zed.dev/blog/windows-progress-report

---

# 23. Final architecture statement

1. **Typed blocks are the primary content model**; per-block VT screens give programs real terminal semantics.
2. **A terminal remains a real terminal**; the alt screen and compatibility mode guarantee fidelity.
3. **A daemon owns execution**, and neither UI actions nor app updates end processes without consent.
4. **Surfaces are first-class**; workspaces and views organize them, panes place them, resources power them.
5. **The sidebar is primary navigation**; splits are optional, and one terminal is a complete workflow.
6. **Windows, Linux, and macOS are equals**, and WSL2 is a first-class place for sessions to run; platform differences stop at the adapter boundary.
7. **Standards first**: OSC 133/7/8/52, kitty protocols, and ACP; Console invents only CROP and its IPC.
8. **Agents are optional ACP peers** behind a permission broker, never a core dependency.
9. **Correctness and performance are release gates.**

**North star:** *Open Console, return to your work instantly, and work with processes, commands, outputs, and tools as coherent objects — not as disposable windows of anonymous text.*

---

# 24. Decisions required from the product owner

1. **Console's own license.** This affects whether any AGPL reference code could ever be used and how libghostty/MIT dependencies are attributed.
2. **History on disk by default** (current default: yes, bounded) versus memory-only by default for privacy.
3. **Automatic shell-integration injection by default** (current default: yes, with opt-out).
4. ~~Linux GUI support at public beta versus macOS-only beta.~~ *Resolved in 1.2:* all three platforms are tier-1 from M0 (ADR-012).
5. **Daemon-crash survival as a v1 promise.** This only becomes cheap if Spike D selects PTY holders, which platform parity now favors (§6.7).
6. **Minimum OS versions** (proposed: Windows 10 22H2, macOS 13, and a glibc baseline for Linux) and whether Windows 10 stays supported for the whole v1 lifecycle.
7. **Default profile on Windows:** PowerShell (current proposal) versus asking on first run whether to default to a WSL2 distro when one is installed.
8. **Elevated profiles (F-046)** in v1, or deferred until after the beta security review.

---

## Appendix A — Revision summary (1.0 → 1.1)

| Area | Change | Sections |
|---|---|---|
| Daemon lifecycle | Added autostart, detachment, idle exit, version skew, and upgrade safety; Spike D | §6.7, §14.3 |
| Segmentation semantics | Defined per-block screens, clear, output between commands, reflow, sync output | §5.5 |
| Shell integration | Automatic injection; presentation-only markers; nonce-verified metadata; `aid` nesting | §5.4 |
| Agents | Replaced bespoke adapter with ACP client; Claude via `claude-agent-acp` | §9 |
| IPC | Protobuf + viewport-windowed subscriptions; JSON CROP with session tokens | §6.5, §8.2 |
| Terminal identity | `TERM=xterm-256color` rationale; capability queries; kitty keyboard | §6.6, §5.7 |
| Security | Echo-back, OSC 52 read, paste sanitization, link schemes, remote graphics | §13.2 |
| Lifecycle UX | Single lifecycle table replaces duplicated §4.5/§10.3 text | §4.5 |
| Scope | Charts → P2; CommandStream/Notebook kinds removed from v1 schema; Project term dropped | §3, §5.2, §15 |
| Metrics | Tightened and made measurable; added throughput and memory metrics | §2.4 |
| New features | Activity/notifications, CLI, reboot restore, configuration | §4.8, §6.1, §10.3, §10.5 |
| References | Verified and updated; added semantic prompts, libghostty-vt, ACP, kitty keyboard, AccessKit | §22 |

## Appendix B — Revision summary (1.1 → 1.2)

| Area | Change | Sections |
|---|---|---|
| Platform strategy | Windows, Linux, and macOS are equal tier-1 platforms from M0 (was: macOS first, Linux by beta, Windows after beta); parity rules; accepted differences | §1, §1.2 (P-11, P-12), §11, ADR-012 |
| Development host | Windows-first contributor workflow: native build/test, `cargo xtask`, repo hygiene, all-platform CI | §11.4, §12, §16 M0, F-047 |
| WSL2 | New execution environment; WSL session host with real Linux PTYs; `wsl.exe` fallback; lifecycle, CROP, kitty graphics, discovery | §3.1, §3.4, §6.8, §8.1, §8.2, Spike E, ADR-013 |
| Domain model | `ExecEnv` in Launch Spec; `EnvPath` for every path, including workspace roots | §3.1, §3.4, §11.3 |
| Windows execution | Pinned side-by-side ConPTY, Job Object containment, termination mapping, environment rebuilt from registry, UTF-8 code page, elevation | §5.3, §6.6, §11.2, ADR-015 |
| Shell integration | PowerShell 7/5.1 injection; cmd prompt-level integration; per-shell rather than per-OS | §5.4, F-029 |
| IPC | Local-endpoint abstraction; named-pipe ACL, SID peer check, first-instance creation | §6.5, §13.2 |
| Daemon lifecycle | Windows detachment (job breakaway), named-mutex single instance, Windows-safe upgrades, Spike D on all platforms | §6.7, §14.3 |
| Storage | Per-platform locations, atomic publish semantics, permissions, antivirus retries, long paths | §10.1 |
| UX/input/rendering | Platform keymaps and chrome, Windows input (AltGr, TSF, ConPTY input), per-backend rendering tests, DPI, fonts, native notifications | §4.2, §4.8, §7.1, §7.2, §7.4 |
| Testing | Per-platform gates and baselines; Windows and WSL2 compatibility rows; adapter contract tests; Spike E | §2.4, §14 |
| Requirements | F-040 – F-047; scenarios N and O | §15, §17 |
| Risks and decisions | ConPTY, job teardown, WSL host, path confusion, antivirus, parity drift; new open questions and product decisions | §19, §20, §24 |
