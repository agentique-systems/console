# Console

## Product & Technical Specification

**Version:** 1.1 (revised architecture baseline; supersedes 1.0)
**Date:** 14 November 2026
**Status:** Design specification — ready for technical review; not yet implemented
**Primary technologies:** Rust, GPUI
**Product category:** Terminal-born, extensible development environment
**Architecture stance:** **Structured-content-first**, GPU-rendered, persistent, terminal-compatible, AI-pluggable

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

---

# 2. Audience, use cases, and success criteria

## 2.1 Primary audience

- Software engineers running several services, builds, test watchers, Git workflows, and REPLs.
- CLI-centric developers who want shell familiarity with a better visual workflow.
- Engineers working across several repositories or contexts.
- Advanced terminal users who need SSH, Neovim, TUIs, and persistent processes.
- Future users of coding agents who need traceable commands, permissions, diffs, and task history.

## 2.2 Core jobs to be done

**J1 — Continue where I left off.** Open Console and regain my workspaces, views, history, scroll positions, and still-running processes.

**J2 — Manage complex work without fighting panes.** Move a terminal, split, resize, maximize, or save a view without restarting anything.

**J3 — Understand what happened.** Navigate command boundaries, copy or rerun a command, see exit status, find a failed test, collapse huge output.

**J4 — Use existing tools unmodified.** Bash, Zsh, Fish, SSH, Neovim, htop/btop, less, compilers, and watchers behave correctly.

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
- Keeping an OS process alive across reboot. A reboot ends processes; only metadata, history, and restart intent are restored.

## 2.4 Success metrics

Targets are **engineering goals to benchmark, not promises**. Every result records hardware, OS, display refresh rate, build profile, and dataset. Regressions beyond 10% against the stored baseline fail CI performance gates and require explicit sign-off.

| ID | Metric | Initial target | Measurement |
|---|---|---:|---|
| M-01 | Warm GUI launch to interactive window | p95 < 500 ms | Daemon already running, warm caches |
| M-02 | Keypress-to-photon for local echo | p95 ≤ 20 ms at 60 Hz; ≤ 12 ms at 120 Hz | Instrumented echo path, input event timestamp → frame presented |
| M-03 | Daemon hop overhead within M-02 | p95 ≤ 1 ms | Daemon-side timestamps, input received → delta sent |
| M-04 | UI frame time while scrolling | p95 ≤ 16.7 ms; no frame > 50 ms | Wheel/trackpad/scrollbar traces on a 1M-line, 10k-block history |
| M-05 | Reconnect to running local session | p95 < 300 ms | IPC connect → first usable frame |
| M-06 | Output flood | ≥ 50 MB/s sustained ingestion of plain text; input echo p95 ≤ 50 ms during the flood | `cat` of a 1 GB file in one session while typing in another |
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
| **Launch Spec** | What a terminal session was started with: program, args, cwd, environment overrides. Used for explicit restart. | Yes |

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
struct Workspace { id: WorkspaceId, title: String, roots: Vec<PathBuf>,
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
```

These are domain pseudotypes, not a stable API. The schema allows n-ary splits; the v1 UI MAY restrict itself to binary splits.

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
| **Terminate session** | Surface shows the exited state; history kept | SIGHUP to the session's process group, then SIGKILL after 5 s *(tunable)*; Windows: close pseudoconsole, then terminate the job | Confirm if a foreground process other than the shell is running |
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

v1 uses normal shell input: the shell's line editor (readline/ZLE/fish) draws into the prompt block and owns key handling. Console provides native selection, copy/paste, block navigation, and palette actions around it.

A future **Console Input Editor** (multiline editing, rich completion) MUST be negotiated through shell integration with a per-shell fallback, and MUST NOT capture keys that belong to the shell or to running programs.

## 4.8 Activity and notifications (new)

Multiplexing many sessions is only useful if the user knows when an unseen session needs attention. For surfaces not currently visible:

- Sidebar views and resource-manager entries show badges for: new output, bell (BEL), command finished (success/failure), and process exited.
- Desktop notifications fire for: commands longer than 10 s *(tunable)* that finish in a non-visible surface, and program-requested notifications (OSC 9 / OSC 777). Program-requested notifications are rate-limited and can be disabled per workspace.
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

## 5.4 Shell integration and segmentation

**Standards used.** Console uses the semantic-prompt markers OSC 133 `A` (prompt start), `B` (input start), `C` (output start), and `D[;exit]` (command end), as described in the FinalTerm-derived semantic-prompts proposal [R10] and documented by VS Code [R3]. It uses OSC 7 for the working directory. Console-specific metadata (exact command line, shell PID, integration version) is carried in a Console-private OSC whose number is fixed in the protocol ADR and checked against known registrations to avoid collisions.

**Injection.** For local Bash, Zsh, and Fish, Console injects integration **automatically** without editing user rc files, using the documented startup hooks (e.g., a wrapper `ZDOTDIR` for zsh, `--init-file`/`--rcfile` for bash, `XDG_DATA_DIRS` vendor config for fish). User configuration still loads normally. Some shells, such as recent fish versions, emit OSC 133 themselves; Console then uses the native markers and adds only its own metadata. Injection can be disabled globally, per workspace, or per surface. Remote shells (over SSH) are integrated only if the user installs the integration script there; Console provides a copyable one-liner.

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
6. **Resize and reflow.** Finished blocks store logical lines with soft-wrap flags and reflow to any width per client. The active block's screen reflows according to the VT library's reflow rules. The alt screen is never reflowed; the application redraws on SIGWINCH.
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

Frontends connect over an authenticated local IPC channel (§6.5).

**Why a separate process:** closing, crashing, or updating the GUI MUST NOT terminate running shells. The boundary also allows multiple windows, the CLI, headless testing, and future remote adapters.

**Limitation:** the base design protects processes across **GUI** exit and crash. A `consoled` crash closes PTY masters, which normally sends SIGHUP to the children. Surviving daemon restarts (crash or upgrade) is addressed in §6.7.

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
- When parsing itself can't keep up past the session's budget, the daemon stops reading the PTY for that session. The kernel's PTY buffer then blocks the writer, which is standard terminal flow control. Other sessions are scheduled fairly (round-robin per parse quantum), so one noisy session cannot starve the rest.
- Derived work (indexing, link detection, search) is deferred during sustained output and catches up afterward. If derived work is dropped, a diagnostic records it.
- Graphics, CROP, and marker payloads have size limits and decode-time limits.

## 6.5 Local IPC protocol

**Transport:** a Unix domain socket in a user-private runtime directory (`$XDG_RUNTIME_DIR/console/` on Linux; a `0700` per-user directory on macOS). On Windows: a named pipe with an ACL restricted to the user's SID. Peer credentials are checked on connect (`SO_PEERCRED` / `getpeereid`); connections from other UIDs are rejected.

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
- **Environment:** inherited from the user's login environment (captured once from a login shell at daemon start on macOS, where GUI apps don't inherit shell environment). Console-internal secrets are never exported. Set: `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=Console`, `TERM_PROGRAM_VERSION`, `CONSOLE_SESSION_ID`, and the CROP endpoint variables (§8.2).
- **Why `xterm-256color`:** a custom `TERM` breaks programs on remote hosts that lack the terminfo entry. A Console terminfo entry MAY be offered later as opt-in. Capabilities beyond xterm's are discovered through standard queries (DA1/DA2, XTVERSION, DECRQM, kitty keyboard query), and Console answers them.
- Each session runs in its own session/process group (`setsid`); signals and termination target the process group. Windows: ConPTY plus a Job Object.
- Per-workspace default cwd and environment overrides apply at spawn only. A running shell's cwd changes independently (tracked through OSC 7).
- A repository root is not treated as a security boundary.

## 6.7 Daemon lifecycle, upgrades, and survival (new)

**Start and discovery:**

- Exactly one daemon runs per user per release channel (stable and preview use separate sockets). The GUI or CLI starts it on demand when the socket is absent, using a lock file to avoid races.
- The daemon MUST be detached from the launching GUI: its own session (`setsid`), standard I/O redirected to its log, and on Linux started as a transient systemd user unit (`systemd-run --user`) when systemd is available. Otherwise teardown of the desktop environment's app scope could kill it. macOS: a detached child of the app is sufficient for v1. A LaunchAgent is evaluated before beta.
- The daemon exits by itself after 10 minutes *(tunable)* with no live resources and no clients. All durable state is in the store, so this loses nothing.
- Logging out of the OS session may end the daemon and its children, depending on OS policy (e.g., systemd-logind `KillUserProcesses`). Console documents this and does not work around it.

**Version skew and upgrades:**

- Updating the app MUST NOT terminate running sessions without explicit user consent.
- Daemon binaries are installed at versioned paths. The updater never replaces or deletes a binary that a running daemon uses.
- The GUI MUST support the current and the previous protocol major, so a one-release-old daemon is always usable. A new GUI keeps using a compatible older daemon until the user restarts it or its sessions end; then the new daemon starts.
- If the running daemon is older than that window, the GUI shows *"N sessions are running in an older Console engine"* with *Leave them running* (they continue headless and stay reachable via `console ls` and the CLI; the GUI starts a new daemon on the next channel socket for new work) / *Restart engine (terminates N sessions)* / *Cancel*.
- **Live upgrade without losing sessions is a P1 goal, chosen by Spike D (§14.3).** Two candidates:
  - (a) **fd handoff** (POSIX): the old daemon serializes state and passes PTY master fds to the new daemon over `SCM_RIGHTS`.
  - (b) **per-session PTY holders**: each session's PTY master is held by a small stable `console-pty-holder` process that relays to the daemon, as in dtach/abduco-style designs. This also makes sessions survive a daemon *crash*, at the cost of one extra process and one extra local hop per session.
- **Daemon crash (v1 contract):** after a restart, sessions whose PTY was lost are marked `Lost`, their history up to the last flushed chunk is kept, and the surfaces offer *Restart*. With candidate (b), sessions survive instead.

---

# 7. GPUI frontend, rendering, and interaction

## 7.1 GPUI's role and status

GPUI owns windows, focus, keymaps and actions, native controls, docking UX, block presentation, text shaping and glyph placement, and GPU scene generation. GPUI entities are **projections** of daemon state; they never own PTYs.

Status as of this revision: GPUI is the UI framework of Zed, which reached 1.0 in April 2026 and ships on macOS, Windows, and Linux [R5]. GPUI as a standalone library has no published API stability guarantee, and several community forks exist. Console MUST pin an upstream revision, keep GPUI-specific code inside `console-ui`/`console-render`, and upgrade it deliberately with smoke tests.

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
- Fonts: ligatures configurable (off by default in terminal regions), fallback chain for symbols and emoji, cell-grid alignment for terminal regions, and proportional text allowed in rich blocks.

## 7.3 Layout engine

View layouts are split trees whose leaves are panes. Drag previews build a draft tree that is committed as one atomic, revisioned mutation.

Initial operations: split, resize (mouse or keyboard), move surface to another pane/view/window, swap, replace, maximize/restore (non-destructive), undo/redo (per view, 100 steps *(tunable)*), apply preset (§4.4). No nested tab groups in v1.

## 7.4 Input routing

Priority order:

1. Modal dialogs and overlays.
2. App-reserved bindings (a small default set; all rebindable), unless **passthrough** is active for the pane.
3. The active surface's handler.
4. The terminal key encoder, which follows the session's current keyboard mode (legacy, modifyOtherKeys, or kitty keyboard protocol flags).

A palette action "Send next key to terminal" covers intercepted keys. Pasted text is sanitized (§13.2) and wrapped in bracketed-paste markers when mode 2004 is set. Console warns before pasting multi-line text into a shell prompt without bracketed paste *(setting)*. IME composition, dead keys, and non-US layouts are in the test matrix (§14.2).

## 7.5 Accessibility

The block model is an accessibility advantage: every command is a discrete, labeled node instead of an undifferentiated screen of text.

- Accessibility tree via AccessKit (macOS NSAccessibility, Windows UIA, Linux AT-SPI) [R16]. GPUI has reportedly gained AccessKit integration in 2026, based on downstream forks and component libraries. M0 MUST confirm this on the pinned revision; if it is absent, it is a release-blocking risk (§19).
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
3. Sixel and iTerm2 inline images only if user demand justifies them. (P2)

Graphics placements belong to the block whose region was active when they arrived and scroll with it. Placements in the alt screen are discarded when it ends.

Other OSC handling: titles (OSC 0/2) are sanitized, length-limited, and shown as the surface subtitle. Notifications (OSC 9/777) and progress (OSC 9;4) follow §4.8. Clipboard follows §13.2.

All terminal-originated graphics are **untrusted**. They are decoded under memory/time quotas (max 50 MP and 100 MB decoded per image; 256 MB per session *(tunable)*).

## 8.2 Console Rich Output Protocol (CROP)

CROP is Console's own versioned protocol for typed rich results. It is **not** a public standard.

**Transport:** local only. Each terminal session's environment contains `CONSOLE_CROP_SOCKET` (the daemon socket path) and `CONSOLE_CROP_TOKEN`, a random capability token scoped to that session. A producer connects, presents the token, and submits JSON messages. Payloads are attached to the session's currently active command block (or a named one). These variables are not forwarded over SSH by default, so CROP is local by construction.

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

## 10.2 Event and snapshot model

- The daemon applies domain mutations in one serialized order per document and per workspace.
- Metadata mutations are transactions with schema version and revision.
- Content is flushed in chunks every 1 s or 256 KB *(tunable)*, whichever comes first. A crash loses at most the unflushed tail.
- Clients reconnect using a sequence watermark (§6.5).
- Schema migrations take a backup copy of the DB first, run in a transaction, and are tested forward from every released schema version. Downgrade is supported by restoring the backup, not by reverse migrations.

## 10.3 Restore after reboot or daemon loss

On daemon start, Console reconstructs workspaces, views, and surfaces from the store. For each surface whose session no longer exists:

- History is shown up to the last flushed chunk, followed by a divider: *"Session ended — system restart"* (or *"— engine stopped"*).
- *Restart* starts a new session from the Launch Spec, using the last OSC 7 cwd for plain shells.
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
- Profiles define a shell, args, environment, and theme; surfaces reference a profile at creation.
- Keymaps are a separate TOML file using GPUI action names.
- Invalid configuration never prevents startup: Console reports the error and uses the last valid values.

---

# 11. Cross-platform strategy

GPUI now ships on macOS, Windows, and Linux in Zed [R5], which lowers the frontend cost of breadth. The remaining platform cost is mostly in PTY, process, and daemon semantics.

| Platform | Execution | Frontend | Priority |
|---|---|---|---|
| macOS | POSIX PTY | GPUI / Metal | First GUI target (M1) |
| Linux | POSIX PTY, systemd user units, process groups | GPUI / Wayland, X11 | Daemon in CI from M0; GUI supported by public beta |
| Windows | ConPTY, Job Objects, named pipes, PowerShell integration | GPUI / Windows | After beta, behind dedicated compatibility work |
| Remote SSH | Standard `ssh` in a PTY | Terminal surface | Supported from M1 |
| Remote daemon | Authenticated client/server | Same surface model | P2 |

Platform adapters stay outside domain types. Unicode, IME, font shaping, clipboard, shell startup, paths, signals, and rendering are tested on each OS.

---

# 12. Rust workspace and module boundaries

Start with fewer physical crates if it speeds development. What matters is the **dependency direction**, enforced in CI (e.g., `cargo deny` bans plus a crate-graph check).

```text
console/
├── apps/
│   ├── console/               # GPUI app + CLI subcommands
│   └── consoled/              # daemon
├── crates/
│   ├── console-domain/        # IDs, entities, invariants, events (no I/O)
│   ├── console-protocol/      # protobuf schema, framing, version negotiation
│   ├── console-pty/           # PTY/process adapters per OS (+ pty-holder if chosen)
│   ├── console-terminal/      # adapter over the chosen VT library
│   ├── console-blocks/        # block document, segmentation state machine
│   ├── console-store/         # SQLite, chunks, assets, index
│   ├── console-mux/           # resource manager, input ordering, scheduling, subscriptions
│   ├── console-shell/         # integration scripts + injection
│   ├── console-ui/            # GPUI views, sidebar, docking, palette
│   ├── console-render/        # height index, virtualization, text/image rendering
│   └── console-integrations/  # CROP server, ACP client (later)
├── integration-tests/  benchmarks/  fixtures/
└── docs/ (architecture/, decisions/, protocols/, product/)
```

```text
console-domain ← console-protocol
      ↑                 ↑
pty · terminal · blocks · store · mux · shell · integrations   (daemon side; no GPUI)
      ↑
apps/consoled

console-ui · console-render → console-protocol (+ domain types)   (GUI side; no PTY access)
```

The domain and protocol crates MUST NOT depend on GPUI. UI crates MUST NOT touch PTY handles or VT-library internals.

## 12.1 Candidate dependencies (evaluate; record choices as ADRs)

- **VT state:** compare
  - **libghostty-vt** (MIT, C ABI declared stable at 1.0 on 6 Nov 2026 [R11]; building it needs a Zig toolchain, which adds a build dependency; Rust bindings exist);
  - **alacritty_terminal** (used by Zed's terminal [R8]);
  - **vte** parser plus custom state.

  Criteria: compatibility test pass rate (§14.2), ability to create many lightweight instances (one per active region), reflow quality, kitty keyboard/graphics support, license, and build complexity.
- **Async runtime:** Tokio in the daemon; GPUI's executor in the app.
- **PTY:** `portable-pty` or direct `rustix`/`nix` + ConPTY bindings; maintenance and signal handling reviewed.
- **Storage:** `rusqlite` (bundled SQLite) + plain files.
- **IPC:** `prost` (§6.5).
- **Agents:** `agent-client-protocol` crate (M6).
- **Accessibility:** AccessKit through GPUI.
- **Tracing:** `tracing` + Tracy/perf integration for frame and IPC timing.
- **UI:** GPUI pinned to an upstream revision.

## 12.2 Licensing

Console's own license is an open product decision (§24). Warp's client is AGPL-3.0, with only its UI framework crates (`warpui_core`, `warpui`) under MIT [R7]. Console MUST NOT copy AGPL code unless Console itself adopts a compatible license. Studying published architecture does not require copying code. Every dependency is checked with `cargo deny` against an allowlist.

---

# 13. Security model

## 13.1 Trust zones

| Zone | Trust | Notes |
|---|---|---|
| GUI user actions | Trusted (user intent) | |
| Daemon and IPC | Trusted local service | Same-UID peers only |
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
- **IPC:** peer UID check; socket directory `0700`; CROP tokens per session; protocol validation with typed errors.
- **Agents:** Permission Broker with audit log; agent-created terminals are visible; no secrets in shell environments.
- **Logs and crash reports:** redaction of known token formats, no output content unless the user attaches it explicitly.
- **Supply chain:** `cargo deny` (licenses, advisories), pinned GPUI, reproducible release builds, signed and notarized binaries, signed updates.

**Default:** a feature that cannot establish a safe trust boundary stays disabled until it can.

---

# 14. Testing and quality strategy

## 14.1 Automated test layers

- **Domain:** layout invariants, lifecycle and reference rules (§3.2), ID handling, migrations.
- **Property-based:** split-tree normalization, undo/redo, segmentation state machine under random marker/byte interleavings, reconnect delta correctness.
- **Fuzzing:** VT parser input, OSC 133/7/Console OSC, kitty graphics APC, CROP JSON, protobuf frames (`cargo-fuzz`, run continuously).
- **PTY integration:** real Bash/Zsh/Fish, signals, resize, prompt lifecycle, mixed stdout/stderr, `printf` without newline, `clear`, background-job output.
- **Multiplexer:** attach/detach, simultaneous input, GUI kill -9, daemon restart, version-skew handshake, flood fairness (M-06).
- **Rendering:** golden-image tests across fonts, DPI, themes, wide/combining glyphs, images.
- **UX:** docking targets, keyboard-only flows, lifecycle dialogs (§4.5).
- **Storage:** large histories, quota pruning, kill -9 during writes (no dangling references), migration from every prior schema.
- **Accessibility:** automated AccessKit tree assertions; manual VoiceOver/Orca passes per milestone.
- **ACP contract tests (M6):** ordering, cancellation, permission approve/deny, agent crash.
- **Performance gates:** M-01…M-08 benchmarks in CI on fixed hardware, with regression thresholds (§2.4).

## 14.2 Compatibility matrix

Before calling the terminal reliable, validate manually and automatically:

- Bash, Zsh, Fish interactive shells, with and without integration; nested shells; `ssh` to a host with and without integration.
- `vim`/`nvim`, `less`, `top`/`htop`/`btop`, `tmux` inside Console, `fzf`, `git` pagers, REPLs (python, node).
- Unicode: combining marks, emoji ZWJ sequences, East Asian wide characters, IME (Japanese, Chinese, Korean).
- SGR including 24-bit color, cursor movement, scroll regions, alt screen, DEC 2026 synchronized output.
- Bracketed paste, application keypad/cursor, modifyOtherKeys, kitty keyboard protocol, mouse modes, focus events.
- OSC 8 hyperlinks, titles, OSC 52 policy, OSC 9/777 notifications, OSC 9;4 progress.
- `TERM`/terminfo behavior locally and over SSH; capability queries (DA1/DA2, XTVERSION, DECRQM).
- Resize with multiple attachments of different sizes.
- Floods, repeated clears, rapid alt-screen toggles.
- An external conformance suite (e.g., `vttest`, and esctest where applicable). Results are recorded per VT-library candidate.

## 14.3 Architecture validation spikes (gating)

**Spike A — Block-first shell correctness:** zsh/bash/fish boundaries, cursor-up redraws inside a block (progress bars), output without newline, exit statuses, `clear`, background-job output, nested shell via `aid`, Neovim in the alt screen. No reconstruction of commands from visible text.

**Spike B — Stress and virtualization:** 10,000 blocks and 1M lines; M-04 and M-08 met; no full-history layout pass per frame; windowed subscriptions keep IPC volume flat during floods (M-06).

**Spike C — Persistent multiplexer:** a shell survives GUI exit and GUI kill -9; two clients reattach; simultaneous input is serialized; sizing follows §6.3; no unintended process termination.

**Spike D — Session survival across daemon replacement (new):** implement fd-handoff (a) and PTY-holder (b) prototypes on macOS and Linux. Measure the added latency (must stay within M-03), process overhead, and code complexity. Verify that an upgrade keeps 20 busy sessions alive. The decision is recorded as ADR-009.

If a spike fails, revise the implementation **without** abandoning the structured-content-first vision, and record the trade-off in an ADR.

---

# 15. Feature requirements and prioritization

**P0** = first usable product (end of M3), **P1** = public beta (M5), **P2** = later. IDs from 1.0 are kept for traceability.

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
| F-029 | Automatic shell-integration injection for bash/zsh/fish, with opt-out (§5.4) | P0 | Spike A |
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

---

# 16. Delivery plan and milestones

## Milestone 0 — Foundations and feasibility

**Deliverables:** repository, CI (macOS + Linux), lint/format, `cargo deny`, GPUI pinned skeleton, daemon skeleton with autostart, protobuf handshake, benchmark harness, VT-library comparison (§12.1), GPUI accessibility check (§7.5), first ADRs.

**Exit criteria:** GUI and daemon communicate and reconnect to a toy resource. Tests run headless. The release build is reproducible on macOS. The VT library ADR is accepted. The GPUI AccessKit status is confirmed.

## Milestone 1 — Block-first terminal vertical slice

**Deliverables:** PTY spawn in the daemon, VT adapter, block document, segmentation with auto-injected integration, per-block screens (§5.5), alt-screen context, GPU text rendering, keyboard/paste/IME.

**Exit criteria:** Spike A passes. Neovim, less, and SSH work. Without integration the experience stays usable.

## Milestone 2 — Persistence and multiplexer

**Deliverables:** windowed subscriptions, attach/detach, reconnect, metadata store, lifecycle actions, multi-client harness, version-skew handling, Spike D.

**Exit criteria:** Spike C passes. The GUI can exit or crash and reopen without killing a running command. Two clients see consistent state. The Spike D decision is recorded.

## Milestone 3 — Console workbench (P0 complete)

**Deliverables:** sidebar workspaces/views, split layouts, view restoration, palette, focus navigation, selection/copy, surface search.

**Exit criteria:** a realistic API server + tests + shell workflow can be created, closed, reopened, and restored without restarting processes. All P0 requirements are met.

## Milestone 4 — Interactions and rich content

**Deliverables:** docking with preview, presets, resource manager, block actions, activity/notifications, CROP + `console show` (image/table/text), kitty graphics, retention and indexed search, accessibility baseline, live daemon upgrade.

**Exit criteria:** Spike B passes. One-pane and multi-pane workflows both feel first-class. Rich payloads are bounded and safe (fuzzing clean for 72 CPU-hours).

## Milestone 5 — Public beta

**Deliverables:** compatibility hardening, Linux GUI support, installer/updater with versioned daemon binaries, opt-in crash diagnostics, settings UI, keymaps, reboot restore, security review (external), user documentation.

**Exit criteria:** compatibility and performance gates pass. Users recover from common failures without losing workspace structure. Known limitations are documented.

## Milestone 6 — Agentic Console (post-core)

**Deliverables:** AgentRun resource, ACP client, Permission Broker, agent surface, Claude via `claude-agent-acp`, diff review, links from tool calls to terminal sessions.

**Exit criteria:** agents add no dependency to core operation. Approvals, cancellation, and local data boundaries are enforced. At least two ACP agents pass the contract tests.

---

# 17. Acceptance scenarios

**A — Single terminal.** *Given* a fresh install, *when* the user launches Console, *then* a default workspace and view open with one terminal surface filling the content area, no split panes, and no tab bar. Shell integration is active (verified block boundaries) for bash, zsh, or fish.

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

**M — Clear (new).** *Given* several finished blocks, *when* the user runs `clear` at the prompt, *then* the new prompt is at the top of the pane and earlier blocks remain reachable by scrolling up.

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
| Overbuilding agent infrastructure early | Medium | ACP reuse; deferred to M6 |
| License conflicts | High | Independent implementation, `cargo deny`, no AGPL code without license decision |
| Close vs terminate confusion | High | Single lifecycle table (§4.5), undo toast, resource manager |
| Cross-platform delays | Medium | Daemon on Linux CI from M0; staged GUI rollout |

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

*Resolved since 1.0:* marker authentication across SSH (§5.4 rules 1–2), reflow with different client sizes (§6.3, §5.5), and how presentation state is split between daemon and GUI. On the last point: layouts, pane scroll anchors, and follow-mode live in the daemon; focus, hover, and drag state live in the GUI window.

---

# 21. Implementation readiness checklist

- [ ] Rust toolchain and GPUI revision pinned; CI on macOS + Linux.
- [ ] Domain ID types, lifecycle invariants (§3.2), and §4.5 semantics encoded as tests.
- [ ] Protobuf handshake, error model, and version negotiation drafted (ADR-010).
- [ ] Daemon autostart/detach/idle-exit prototype (§6.7).
- [ ] VT library comparison completed (ADR-011).
- [ ] Shell integration scripts for bash/zsh/fish with nonce and injection (ADR-008).
- [ ] Per-block screen semantics prototyped, including `clear` and background output (§5.5).
- [ ] GPU render and flood benchmarks in CI.
- [ ] GPUI AccessKit status confirmed.
- [ ] Threat model for OSC, graphics, clipboard, IPC, CROP reviewed.
- [ ] Schema migration and backup/restore tests.
- [ ] Spikes A–D recorded.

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

---

# 23. Final architecture statement

1. **Typed blocks are the primary content model**; per-block VT screens give programs real terminal semantics.
2. **A terminal remains a real terminal**; the alt screen and compatibility mode guarantee fidelity.
3. **A daemon owns execution**, and neither UI actions nor app updates end processes without consent.
4. **Surfaces are first-class**; workspaces and views organize them, panes place them, resources power them.
5. **The sidebar is primary navigation**; splits are optional, and one terminal is a complete workflow.
6. **Standards first**: OSC 133/7/8/52, kitty protocols, and ACP; Console invents only CROP and its IPC.
7. **Agents are optional ACP peers** behind a permission broker, never a core dependency.
8. **Correctness and performance are release gates.**

**North star:** *Open Console, return to your work instantly, and work with processes, commands, outputs, and tools as coherent objects — not as disposable windows of anonymous text.*

---

# 24. Decisions required from the product owner

1. **Console's own license.** This affects whether any AGPL reference code could ever be used and how libghostty/MIT dependencies are attributed.
2. **History on disk by default** (current default: yes, bounded) versus memory-only by default for privacy.
3. **Automatic shell-integration injection by default** (current default: yes, with opt-out).
4. **Linux GUI support at public beta** (current plan) versus macOS-only beta.
5. **Daemon-crash survival as a v1 promise.** This only becomes cheap if Spike D selects PTY holders.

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
