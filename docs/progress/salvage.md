# Salvage audit: v1.2 code against spec v2.0 (WP M0-01)

Base: `main` at `51f00ef` (2026-11-15). Read-only audit; nothing was built. Spec citations are
v2.0 sections. Line counts are from `wc -l` on tracked files; "src" means everything outside
`tests/`, `benches/`, `examples/` and `*_tests.rs` (so inline `#[cfg(test)]` modules count as
src). Test counts are `#[test]`/`#[gpui::test]`/`#[tokio::test]` attributes plus `proptest!`
blocks.

Verdicts:

- **Keep**: stays in place under its §14.1 name; only the listed edits.
- **Port**: the named files move (or are copied) into the named §14.1 crate with the listed
  changes; everything else in the crate is retired with it.
- **Retire**: deleted, after the listed preconditions hold.

Every comment in the old code cites spec **v1.2** section numbers (counts in appendix B). A
port re-cites v2.0; a citation is never carried over unchanged.

---

## 1. Summary

| Path | Rust lines src / tests | Tests | Verdict | §14.1 target | Forcing spec |
|---|---:|---:|---|---|---|
| `crates/console-domain` | 1,700 / 396 | 58 + 2 pt | Port `ids`, `env`, `layout`, parts of `model`; retire `block`, `session` | `console-domain` | §2.2–§2.5, §3.9, §6.6 |
| `crates/console-protocol` | 1,564 / 0 | 53 + 3 pt | Port framing, handshake, version, error, endpoint, build; retire `session.proto`, toy messages, block conversions | `console-protocol` | §7.2, §7.3, §7.4 |
| `crates/console-platform` | 13,956 / 8,533 | 380 + 4 pt | **Keep**; retire `spawn/broker.rs` (WMI); port `procenv`, `profiles` | `console-platform` | §6.8, §6.7, §10.6 |
| `crates/console-pty` | 5,408 / 4,190 | 107 + 3 pt | **Keep** (M0-04 adds inherited handles) | `console-pty` | §6.7, §5.8, §4.3 |
| `crates/console-terminal` | 2,716 / 3,194 | 52 + 4 pt | Keep scanner, `VtScreen`, suite, alacritty adapter (M0-05 owns); retire `ghostty.rs` | `console-terminal` | §5.2, §5.6, §5.7 |
| `crates/console-input` | 1,760 / 3,101 | 101 + 3 pt | Port into `console-terminal` (key encoder) | `console-terminal` | §5.5, §14.1, D-05 |
| `crates/console-blocks` | 9,059 / 8,168 | 236 + 13 pt | **Retire**; salvage `history/wrap.rs`, region-clean rules | `console-text`, `console-session` | D-01, §4.3, §4.5, §5.7 |
| `crates/console-mux` | 9,145 / 10,851 | 191 + 7 pt | **Retire**; port `session/` pieces | `console-session`, `apps/console-host` | §6.3, §7.4, §14.2 |
| `crates/console-shell` | 4,213 / 5,006 | 147 + 2 pt | **Retire**; port launch mechanics, cmd prompt, token helpers | `console-kernel` | D-02, §4.3, §4.4 |
| `crates/console-store` | 1,692 / 1,563 | 63 + 2 pt | **Keep** | `console-store` | §10.1, §10.2 |
| `crates/console-render` | 6,557 / 11,643 | 237 + 9 pt | Port `height_index`, `viewport`, `collapse`; retire `document/` | `console-document-view` | §8.2, §7.4 |
| `crates/console-client` | 4,228 / 1,781 | 71 + 1 pt | Port connection core; retire toy and v1 session/document API | `console-client` | §7.2, §7.5, §6.8 |
| `crates/console-ui` | 20,184 / 14,882 | 582 + 3 pt | Port `terminal/`, `input/` (to key events), `blocks/` (as cell chrome), `root`, daemon connection; retire `session/`, `daemon/{toy,terminal}.rs` | `console-ui` | §5.5, §3.4, §8.2 |
| `crates/console-wsl` | 5,756 / 1,167 | 106 + 5 pt | Port, deferred to M3 (leave untouched until then) | session host + `apps/console-wsl-agent` | §6.10, §13.4 |
| `crates/console-wsl-host` | 6 / 0 | 0 | **Retire now** | (`apps/console-wsl-agent` in M3) | §6.1, §14.1 |
| `apps/consoled` | 7,367 / 4,358 | 158 + 1 pt | Port server skeleton; retire `sessions/`, `toy.rs`, five dependencies | `apps/consoled` | §14.2, §6.4 |
| `apps/console` | 311 / 638 | 17 | **Keep** (GUI-subsystem and CLI work pending) | `apps/console` | §6.1, §13.3 |
| `xtask` | 5,689 / 0 | 149 | **Keep**; update hygiene tables | `xtask` | §13.5, §14.2 |
| `integration-tests` | 6,692 / 3,657 | 48 | Port daemon harness; retire Spike A and `ToyShadow` | `integration-tests` | §15.1 |
| `benchmarks` | 8,299 / 1,244 | 166 + 2 pt | Keep harness and `ipc`; retire v1 `delta`/`codec`, stored baselines | `benchmarks` | §1.5, §15.1 |
| `scripts/` | 307 (PowerShell, sh) | — | Keep during the bootstrap period; retire `ci-gate.ps1` | local tooling | §13.5 |

§14.1 crates with **no** salvage source (written new): `console-text` (seeded from
`console-ui/src/terminal/batch.rs` clusters and `console-blocks/src/history/wrap.rs`),
`console-kernel` (M0-04, seeded from `console-shell`), `console-session` (seeded from
`console-mux/src/session`), `console-sync`, `console-document-view` (seeded from
`console-render`), `console-crop`, `apps/console-host`, `apps/console-wsl-agent`.

The lead's expectation is confirmed with five corrections:

1. "Retire the second VT backend" is premature for `alacritty_terminal`: §5.7 makes it the
   **fallback** and Spike V (M0-05) decides; M0-05's brief forbids removing either library.
   What must go regardless is `console-terminal/src/ghostty.rs`, because it uses the
   third-party `ghostty-vt` crate (§5.7 "Console's own thin binding"; §13.5 "no network
   access during `cargo build`").
2. `console-shell` scripts give the **launch mechanics** (rcfile wrapper, `ZDOTDIR`,
   `XDG_DATA_DIRS`, `-NoExit -Command`, cmd `PROMPT`) that §4.4's table names, not a start for
   the kernel loop itself: every script body is a prompt hook that emits OSC 7711 and never
   reads commands from a channel. The loop is new code.
3. `console-ui/src/input` is not "input plumbing" as it stands: it encodes bytes in the GUI
   (§5.5 "Clients … never encode bytes themselves"). Its GPUI-event handling (IME, dead keys,
   AltGr, mouse claims, focus) ports; its output changes from bytes to key events.
4. `console-wsl` is not mentioned: it holds 5,756 lines of path translation, quoting, URI
   resolution, and a host channel with flow control that M3 needs. Leave it untouched until
   then.
5. Idempotency lives in three places: `console-client` (`OperationId`), `consoled`
   (`sessions/mod.rs` key table) and the protocol rule in `ipc.proto`; port all three
   (§7.5 now says 5 minutes; v1 keeps keys 60 s, ≥ 1,024 keys).

---

## 2. Cross-cutting findings

### 2.1 Architecture conflicts in the current crate graph

| Conflict | Where | Spec sentence |
|---|---|---|
| The daemon links the PTY, the emulator, the block engine, the session runtime, and the shell scripts | `apps/consoled/Cargo.toml` depends on `console-pty`, `console-terminal`, `console-blocks`, `console-mux`, `console-shell` | §14.2 "The daemon never depends on `console-terminal` or `console-pty`: it does not parse terminal output or own pseudoterminals"; §2.2 "A session host owns … its pseudoterminal …, its terminal emulator" |
| The GUI encodes key bytes | `console-ui` → `console-input`; `console-ui/src/input/state.rs` emits `InputRequest::Send { bytes }` | §5.5 "key encoding happens in the session host … Clients send key events … and never encode bytes themselves"; D-05 |
| The daemon lays rows out per client width | `console-mux/src/publish` (per-subscriber `cols`, windows); `session.proto` `RowsDelta.cols`, `DocumentSubscribeRequest.layout_cols` | §7.4 "The daemon never lays text out for a client. Finished output is wrapped by each client at its own width"; "Lines are never pushed" |
| Block segmentation from prompt hooks | `console-blocks/src/segmenter.rs`, OSC 7711/133 scripts | §4.3 "Standard markers … never create run boundaries for Full-level kernels"; §4.5 rule 4; D-01, D-02 |
| A second VT parser inside Console | `console-blocks/src/engine/watch.rs` (1,558 lines) | §5.7 "it does not implement terminal emulation itself"; COMMON priority 4 |
| WMI process creation | `console-platform/src/spawn/broker.rs` (1,180 lines) | §6.8 "Console MUST NOT use process-creation techniques commonly associated with malware (for example WMI `Win32_Process.Create`)" |
| A secret in a child's environment | `CONSOLE_BOOTSTRAP_TOKEN` (`console-shell/src/inject.rs`, all scripts) | §4.4 item 8 "Nothing secret appears on a command line or in the environment of any process" |
| History held in daemon memory, 256 MiB per session | `console-mux` `memory_budget_bytes` (archived F-61) | §10.3 session host ≤ 8 MB unacknowledged; daemon ≤ 1 MB tail per kernel session |
| Frame limit 4 MiB | `console-protocol/src/frame.rs` `DEFAULT_MAX_FRAME_LEN` | §7.2 "Maximum frame 1 MiB *(tunable)*" |
| Environment names | `procenv` sets `CONSOLE_SESSION_ID`, strips only `CONSOLE_INTERNAL_*`, `CONSOLE_LOG*`, `CONSOLE_CROP_*` | §6.7 `CONSOLE_KERNEL_SESSION_ID`; "No `CONSOLE_*` variable is inherited from Console's own environment"; §9.1 `CONSOLE_CROP_ENDPOINT` |
| Metric ids | `benchmarks/baselines/windows/M-03.*`, `M-05.*`; comments everywhere | v2 renumbered §1.5: v1 "M-03 daemon hop ≤ 1 ms" is v2 **M-04**; v1 "M-05 connect" relates to v2 M-07; v1 "M-07 idle" is v2 M-09 |

### 2.2 `cfg(windows|unix|target_os)` outside the adapter crates

New allow-list (COMMON, §13.1 rule 3): `console-platform`, `console-pty`,
`apps/console-wsl-agent`, GPUI crates. Real uses (doc-comment mentions excluded):

| Crate | src | tests | Note |
|---|---:|---:|---|
| `console-wsl` | 3 (`install.rs:211`, `path.rs:781,793`) | 5 | was an adapter crate in v1; not in the v2 list |
| `console-shell` | 0 | 2 (`tests/live/main.rs:25`, `tests/support/mod.rs:31`) | v1 hygiene allow-list entry |
| `integration-tests` | 4 (`src/os.rs:21–28`) + `os/{win,unix}.rs` | — | v1 allow-list entry; test tooling |
| `benchmarks` | 12 (`src/lib.rs` 2, `src/machine.rs` 10) | — | tooling |
| `xtask` | 49 (mostly rule data in `hygiene/oscfg.rs`) | — | tooling |
| `console-ui` | 6 (`terminal/metrics.rs` font defaults) | 4 | GPUI crate: allowed |
| `apps/console` | 0 | 2 (`tests/e2e.rs`) | GPUI crate: allowed |
| everything else | 0 | 0 | — |

### 2.3 Security software (§12.3) and WMI (§6.8)

- **Violation:** `console-platform/src/spawn/broker.rs` starts a helper through WMI
  `Win32_Process.Create` (`IWbemLocator`, `CoCreateInstance`) when the launcher's job forbids
  breakaway. Exposed through `SpawnMethod::Broker`, `BrokerHelper`, `broker_helper_main`,
  `spawn_detached_with`. Callers: `apps/console/src/main.rs:78`, `apps/consoled/src/lib.rs`
  (docs), `apps/consoled/tests/launch.rs`, `console-client/src/{lib,options,start}.rs`,
  `integration-tests/src/{runner,harness,script}.rs`, `src/bin/it_client.rs`,
  `tests/scenarios.rs:575`, `console-platform/tests/{spawn,spawn_plain}.rs`.
- No other finding. No `-ExecutionPolicy`, `-EncodedCommand`, `Set-ExecutionPolicy`,
  `[powershell]::Create`, `AddScript`, `Clear-History`, or `Invoke-Expression` in product
  code or scripts; the hits in `console-shell/src/inject.rs:689–698, 873–874` are test data
  inside `#[cfg(test)]` asserting that Console never adds a policy. The withdrawn launch
  (commit `552e733`, Defender `Trojan:Win32/ClickFix.ZZI!MTB`) is not reachable from `main`.
- Read-only WMI **queries** (`Get-CimInstance Win32_Process`/`Win32_Processor`) appear in test
  and measurement code only: `console-shell/tests/live/harness.rs:949,1004`,
  `console-ui/tests/terminal_e2e.rs:86,102`, `apps/console/tests/e2e.rs:135`,
  `console-ui/tests/uia_probe.ps1:264`, `benchmarks/src/machine.rs:348`,
  `console-ui/examples/grid_demo_measure.ps1:164,171`, `scripts/dev-env-probe.ps1`. They
  create no process; not a §6.8 violation. Prefer `console_platform::process` where it can
  answer the same question.

### 2.4 Comments that narrate work packages

Counted with `\bWP ?M[0-9]|work package|\bM[0-9]-[0-9]{2}\b|\breview(er)?\b|\bround [0-9]\b|STATUS|\bF-[0-9]{1,3}\b`
on comment lines (`//`, `#`, `*`). Every port strips them (COMMON code conventions).

| Crate | Lines | Crate | Lines |
|---|---:|---|---:|
| `console-ui` | 69 | `console-render` | 21 |
| `console-pty` | 51 | `console-platform` | 20 |
| `console-mux` | 34 | `console-blocks` | 20 |
| `console-shell` | 26 | `benchmarks` | 20 |
| `xtask` | 26 | `apps/consoled` | 18 |
| `integration-tests` | 22 | `console-terminal` | 5 |
| `console-wsl` | 4 | `console-input`, `apps/console` | 3 each |
| `console-store` | 2 | `console-client`, `console-protocol`, `console-wsl-host` | 1 each |
| `console-domain` | 0 | `scripts/` | 0 |

The manifests are the densest source: section banners such as `# --- WP M1-17 (session
runtime) appends below this line` in `console-mux`, `console-platform`, `console-pty`,
`console-ui`, `xtask/Cargo.toml`, and `integration-tests/Cargo.toml`.

---

## 3. Per crate and app

### 3.1 `crates/console-domain` — port in part (M0-02 is doing it)

| File | Lines | Verdict | Change and reason |
|---|---:|---|---|
| `src/ids.rs` | 192 | Port | Id set of §2.4: `WorkspaceId, ViewId, PaneId, SurfaceId, DocumentId, CellId, RunId, KernelSessionId, AssetId` (+ `ProfileId`, §2.5). Drop `ResourceId`, `BlockId`, `TerminalSessionId`. Macro and UUIDv7 validation stay. |
| `src/env.rs` | 107 | Port | `LaunchSpec` gains `level: KernelLevel` (§2.5, §4.2). `ExecEnv`, `EnvPath` unchanged (§2.5, §13.4). |
| `src/layout.rs`, `src/layout_tests.rs` | 482, 396 | Port | Tree ops match §3.9. Add undo/redo (100 steps), minimum pane 20 × 4, presets (§3.9). |
| `src/model.rs` | 384 | Port the rules, not the types | Keep: revision-checked `edit_layout` (§3.9 stale revision), `close_view_impact` (§3.10), "nothing ends because a reference count reached zero" (§2.2). Change `Surface`: `profile`, `kernel: Option<KernelSessionId>`, `revision` (§2.5); no `SurfaceKind::Terminal`, no `ResourceBinding`. |
| `src/session.rs` | 189 | Retire | v1 `Creating/Running/Terminating/Exited/Lost` → §6.6 `Starting/Failed/Idle/Busy/Ending/Ended/Lost`. |
| `src/block.rs` | 317 | Retire | Blocks, `Trust`, `CommandMeta` → `Cell`/`Run` (§2.3, §2.5). Precondition: no user left (`console-blocks`, `console-mux`, `console-render`, `console-protocol::convert`, `console-ui/src/blocks`). |

Keep tests: `layout_tests.rs`, the layout and state-machine proptests (rewrite the latter for
§6.6), id round-trips. cfg: 0. Narration: 0.

### 3.2 `crates/console-protocol` — port in part (M0-02)

| File | Lines | Verdict | Change |
|---|---:|---|---|
| `src/frame.rs` | 257 | Keep | `DEFAULT_MAX_FRAME_LEN` 4 MiB → 1 MiB (§7.2). `STREAM_FRAME_TARGET_LEN` 64 KiB stays (§7.2). |
| `src/handshake.rs`, `src/version.rs` | 330, 175 | Keep | `ClientKind` adds `HOST` (§7.2). `daemon_instance_id` (16 bytes) already there. |
| `src/error.rs` | 214 | Port | §7.3 codes add `Busy`; v1's `INVALID_REQUEST = 7` is not in §7.3 (keep as an addition by ADR, or fold into `Unsupported`). |
| `src/endpoint.rs` | 157 | Keep | `Channel` (§6.8 channels; tests use unique channels). |
| `build.rs` | 12 | Keep | `protox` + `prost-build`, no `protoc` (§13.5). |
| `src/convert.rs` | 376 | Port in part | Keep `ExecEnv`/`EnvPath`/`LaunchSpec`; retire block, trust, `CommandMeta`, `SessionState` conversions. |
| `proto/console/v1/ipc.proto` | 265 | Port in part | Keep `Hello`, `HelloAck`, `Error`, `Ping`, `DaemonStatus`, `DaemonStop` (CLI `console daemon status` / `stop`, §6.1) and the evolution rules header. Retire `Toy*` messages and `capability::TOY`. |
| `proto/console/v1/session.proto` | 546 | Retire | v1 block document (`BlockInfo`, `RowsDelta.cols`, `layout_cols`, `DocumentSetWindow`, `Trust`, `VerificationLost`) contradicts §7.4. Precondition: C-2.0 client and host schemas, and no user left (S12 below). |

Keep tests: framing limits (oversized, truncated), negotiation, handshake bounds. cfg: 0.

### 3.3 `crates/console-platform` — keep; retire the WMI broker

| Module | Lines src | Verdict | Change |
|---|---:|---|---|
| `ipc/` (`mod`, `blocking`, `frame`, `unix`, `windows`) | 2,712 | Keep | Matches §7.1 (pipe `\\.\pipe\console-<channel>-<SID hash>`, DACL user + SYSTEM, first instance, remote rejected, peer SID/UID check; Unix socket in a `0700` directory). Add: a per-session-host endpoint registered in the runtime directory for daemon reconnect (§6.3); Windows has no runtime directory today (`Dirs.runtime = None`), so the registration location is open. `AbortHandle` stays. |
| `dirs/` | 784 | Keep | Matches §10.1 table. `integration_dir` becomes the kernel-script directory (§4.1 "Integration is added without editing any user file"). |
| `instance.rs` | 177 | Keep | §6.8 "a named mutex … including the user's SID hash on Windows" (ADR-020 is now the spec). |
| `fs.rs`, `fs/` | 1,026 | Keep | §10.2 atomic publish (`MoveFileExW` with `REPLACE_EXISTING \| WRITE_THROUGH` after `FlushFileBuffers`; directory `fsync`), sharing-violation retries; §10.5 user-only; §13.4 long paths, `is_wsl_share`. |
| `procenv/` | 2,560 | Port | `CONSOLE_SESSION_ID` → `CONSOLE_KERNEL_SESSION_ID`; remove **every** `CONSOLE_*` from login environment and overrides (§6.7; `console_shell::is_reserved_env` already has the rule); CROP names per §9.1. Registry rebuild (Windows), login-shell capture (macOS) match §6.7. |
| `process/` | 887 | Keep | Pinned `ProcessHandle` (handle / pidfd / start time); the daemon harness and host reconnection need it. |
| `control/` | 1,652 | Keep | Foreground daemon stop events (§13.5 `consoled --foreground`). |
| `profiles.rs` + 4 files | 1,803 | Port | Emit v2 profiles (`ProfileId`, `LaunchSpec.level`, presentation settings, §2.1, §10.6). WSL discovery: §6.10 says `wsl.exe --list --verbose` with the Lxss key as fallback; v1 reads Lxss only because `wsl.exe` hangs on this PC. Either call `wsl.exe` with a timeout or record the deviation. |
| `spawn/{mod,win,unix}.rs` | 1,152 | Keep | `DETACHED_PROCESS \| CREATE_NEW_PROCESS_GROUP \| CREATE_BREAKAWAY_FROM_JOB`; `setsid`; `systemd-run --user --scope` (§6.8). Remove the `Broker` method; `InsideJob` stays as the honest report. |
| `spawn/broker.rs` | 1,180 | **Retire now** | §6.8 MUST NOT (WMI). §6.8's replacement is a per-user scheduled task registered by the installer (M4). |

Manifest after the broker: drop `windows` features `Win32_System_Wmi`, `Win32_System_Com`,
`Win32_System_Ole`, `Win32_System_Variant`, `Win32_System_Memory` (only `broker.rs` uses
them); `Win32_System_Console` stays (`control/win.rs`). `tests/spawn_plain.rs` (176,
`harness = false`) exists for the broker path; rewrite as "daemon outlives its launcher" with
`InsideJob` accepted (or a visible `SKIP`) under a non-breakaway job.

Keep tests: `tests/{ipc,dirs,fs,instance,control,process,procenv,procenv_unix,procenv_windows,profiles,profiles_live}.rs`,
`tests/proc/mod.rs` (`PidGuard`, `ChildGuard`, `win::Job`), `tests/spawn.rs` without the broker
cases. cfg: allowed (71 src, 74 tests). Narration: 20.

### 3.4 `crates/console-pty` — keep

Matches §6.7's termination table exactly (`pty.rs:156–158`: `0x03`; `SIGHUP`/`ClosePseudoConsole`;
`SIGKILL`/`TerminateJobObject`), §5.8 items 1–3 (`pin.rs`, `conpty/api.rs` loads
`<dir>\conpty.dll` with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`;
`noise.rs` removes one leading copy of the start-up sequence), ADR-018 direct bindings.

| Part | Lines | Note |
|---|---:|---|
| `src/{lib,pty,error,unix,win}.rs` | 1,701 | Keep. M0-04 adds inherited extra handles (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, fds) for the kernel channel (§4.3). |
| `src/conpty/{api,cmdline,error,mod,session}.rs` | 2,183 | Keep. `cmdline.rs` refuses `.bat`/`.cmd` programs and quotes `cmd.exe` arguments as data. |
| `src/{pin,noise}.rs` | 371 | Keep; M0-06 may move the pin. |
| `src/bin/{conpty_fixture,pty_fixture}.rs` | 1,153 | Keep (test fixtures, never shipped). |

Gap: §5.8 item 4 (UTF-8 code page 65001 in every native session) is done today by the shell
scripts (`console-init.cmd` `@chcp 65001`, `bash-init.bash:117` `chcp.com 65001`,
`console.ps1:164` `[Console]::OutputEncoding`); only an attached process can set it. In v2 it
belongs to the kernel bootstrap (M0-04) or the session host.

Keep tests: all of `tests/conpty/**` (characterisation, M0-06 reuses), `tests/contract/**`
(same suite on every OS), `tests/shared/proctable.rs` (the parent-link rule: a child counts
only if not older than its parent). cfg: allowed (25 src, 15 tests). Narration: 51 (mostly
"WP M0-04"/"M1-07" in test docs and the manifest).

### 3.5 `crates/console-terminal` — keep, under M0-05

| File | Lines | Verdict | Change |
|---|---:|---|---|
| `src/scanner.rs`, `src/scanner/tests.rs` | 674, 953 | Keep (M0-05 leaves it as is) | The intercepted set changes: kernel markers (private OSC carrying `run_id` + token, §4.3) replace `CONSOLE_OSC = 7711`; add §5.6's OSC 0/2/8/9/9;4/52/777; OSC 133 is kept only for §4.10 sub-runs (P2). The `CAN` neutral cut stays (§5.2 "Removing a marker never lets the bytes on either side join"). |
| `src/screen.rs` | 450 | Port into M0-05's adapter API | `VtScreen` + `Row`/`StyleRun` → logical lines with hyperlink annotations (§7.4 kind 2) and a live-screen view (kind 3); add position-stamped effects and `clean_primary()` (archived F-40). |
| `src/alacritty.rs` | 1,124 | Keep until Spike V decides | §5.7 fallback. Its six upstream workarounds are evidence. |
| `src/ghostty.rs` | 401 | **Retire** when M0-05's own binding lands | Uses `ghostty-vt` 0.9.0 (third party; build script downloads; `ureq` → `webpki-roots` CDLA-Permissive-2.0 fails `cargo deny`). §5.7, §13.5. |
| `src/conformance.rs` | 1,656 | Keep (M0-05 extends) | §15.1 emulator conformance. |
| `tests/bounded.rs`, `examples/vt_bench.rs` | 331, 254 | Keep | `vt_bench.rs:73` reads memory with `powershell -NoProfile -Command`; use `console_platform::process` when ported. |

After Spike V: the losing library and its feature leave the build (§5.7 "the other library is
not kept in the build"). cfg: 0. Narration: 5.

### 3.6 `crates/console-input` — port into `console-terminal`

The pure encoders (`event`, `key`, `kitty`, `legacy`, `modes`, `mok`, `mouse`, `paste`,
`win32`; 1,760 lines) move into `console-terminal` as the key encoder of §14.1, called by the
session host with the emulator's current modes (§5.5). Changes:

- `KeyEvent` must carry what §5.5 lists: "modifiers with side, AltGr state, repeat, physical
  key where the platform provides it". Today `Modifiers` has no side, `AltSide` is
  macOS-only, `Win32Key` carries vk/scan. The event type becomes a protocol message (M0-02).
- `TerminalModes` is filled from the emulator (§5.5), not mirrored from the daemon.
- Open requests from v1 (archived M1-14 §4): C1 AltGr text under kitty flag 8 without 16,
  C2 `encode_text` for committed IME text, C4 alternate scroll (DECSET 1007).
- Paste sanitising (`paste.rs`) matches §12.2 and stays with the encoder.

Precondition for deleting the crate: `console-ui` no longer depends on it (it is GPUI, so
remote builds are needed). Keep tests: all of `tests/encode/**` (3,101 lines, written from
the protocol documents). cfg: 0. Narration: 3.

### 3.7 `crates/console-blocks` — retire

The block document, the OSC 133/7711 segmenter, verified-marker handling, and the per-block
engine are the v1 user model (D-01 rejects "a block stream where each command gets its own
terminal screen"; §4.3, §4.5 rule 4).

| File | Lines | Fate |
|---|---:|---|
| `src/history/wrap.rs` | 351 | **Port** to `console-text` / `console-document-view`: run-based wrapping of a logical line at any width in O(runs) (§8.2 "wrap at pane width"). |
| `src/history/store.rs`, `index.rs`, `mod.rs` | 1,220 | Reference only: compact logical-line storage (text chunks + 4-byte line index, sparse per-width row checkpoints). Ideas for the store's output chunk + line index (§10.1); the code is in-memory. |
| `src/engine/inner.rs`, `mod.rs` | 2,277 | Reference for `console-session`: harvest rows at a boundary, then clean the grid with eight controls; DEC 2026 hold; feed loop with a per-call bound; reply hand-back. §5.3 now states the ADR-022 rule ("primary screen is cleared … modes persist"). |
| `src/engine/watch.rs` | 1,558 | Retire (second parser; §5.7). |
| `src/engine/marker.rs`, `origin.rs` | 690 | Retire (OSC 7711 verification; mouse origin of a block region). |
| `src/segmenter.rs`, `document.rs`, `action.rs`, `input.rs`, `rows.rs`, `lib.rs` | 2,820 | Retire. The prompt-level rule (ADR-021 §2) informs cmd's Prompt level (§4.2). |
| `src/sanitize.rs` | 143 | Port the idea (keep LF/TAB, strip other controls, cut at a char boundary) for titles (§5.6: sanitised, ≤ 1,024 characters). |

Preconditions: `console-mux`, `consoled`, `integration-tests/src/spike` no longer depend on
it; `wrap.rs` ported. Keep tests: `tests/history.rs` reflow cases (port with `wrap.rs`);
`benches/history.rs`. The rest (`tests/{behaviour,engine,properties,history_stress}.rs`,
6,145 lines) tests block semantics and goes. cfg: 0. Narration: 20.

### 3.8 `crates/console-mux` — retire; port the session runtime's machinery

`publish/` (4,307 lines src + 6,635 test) is the v1 C-1.2 publisher (per-subscriber widths and
windows, pushed rows): retire (§7.4). `session/` (4,824 lines) is the in-daemon session runtime;
its engine moves into a process (§6.3) but most mechanisms carry over:

| File | Lines | Port to `console-session` / `apps/console-host`? |
|---|---:|---|
| `session/input.rs` | 434 | **Port**: one queue, one lock, one sequence number per session; replies (e.g. to `CSI 6n`) jump the queue between chunks (§4.6 "serialized per kernel session with one monotonic sequence number"). Size authority (§7.6) is here too. |
| `session/sched.rs` | 228 | Port the idea to the **daemon** (§6.5 "The daemon serves hosts fairly (round-robin per batch)"); a host has one session. |
| `session/worker.rs`, `runtime.rs`, `handle.rs` | 1,953 | **Port** the thread model (worker, reader, writer, waiter; no polling), panic isolation (an engine or sink panic ends no process), termination escalation (graceful, then forced after a grace, §6.7 5 s), and the "terminal held by a background job" handling. |
| `session/pty.rs` | 163 | Port (`PtyHost` seam for scripted tests). |
| `session/launch.rs` | 579 | Port the rule "an integrated launch refused by the OS falls back to a plain spawn and says so" (§4.2 fallback to Prompt or Raw). Drop the injection-plan code. |
| `session/types.rs`, `mod.rs`, `engine.rs` | 858 | Rewrite against §6.6 states and the host protocol. |
| `session/verify.rs` | 549 | Retire (ADR-008 verified channel). |
| `session/fixture.rs` | 60 | Port (test fixture binary). |
| `publish/**` | 4,307 | Retire. Its oracle test approach (`publish/tests/oracle.rs`: a model client against the publisher with reconnects and slow clients) is what §15.1 asks of `console-sync`; the code is v1-typed. |

Preconditions: `consoled` and `integration-tests` no longer depend on it; `console-session`
holds the ported pieces with their tests. Keep tests (port): `tests/session_fake.rs` (2,201;
ordering, backpressure, fallback under a scripted PTY), `tests/session_live.rs` (968; real
shells), `tests/session_util/`. cfg: 0. Narration: 34.

### 3.9 `crates/console-shell` — retire; port into `console-kernel` (M0-04)

| File | Lines | Fate |
|---|---:|---|
| `scripts/bash-init.bash` | 119 | Port the launch part: `--init-file` wrapper that sources the user's files in bash's order, once (§4.4 table "`--rcfile` wrapper"). Prompt-hook body retires. |
| `scripts/zsh-{env,login,profile,rc}.zsh` | 135 | Port: `ZDOTDIR` chaining to the user's files (§4.4 table). |
| `scripts/console.fish` | 184 | Port: vendor directory on `XDG_DATA_DIRS`; `--features no-mark-prompt` (§4.4 table). |
| `scripts/console.ps1` | 310 | Port the constraints (inline text with no `"`, comment lines stripped, parses on 5.1; `-NoExit -Command` after the user's arguments; constrained-language guard). Body retires. |
| `scripts/console-init.cmd` + `CMD_PROMPT` in `src/scripts.rs` | 1 + part | **Port as-is** for cmd's Prompt level (§4.4 "`PROMPT` carries prompt markers"; `chcp 65001`, §5.8 item 4). |
| `scripts/console.bash`, `console.zsh` | 504 | Retire (prompt hooks). |
| `src/detect.rs` | 190 | Port (`ShellKind` from a file name; `System32\bash.exe` is the WSL launcher, not bash). |
| `src/token.rs` | 228 | Port the helpers (OS random, 128-bit hex, constant-time compare via `subtle`, overwrite on drop) for §4.3's per-run token. |
| `src/inject.rs` | 1,107 | Port `is_reserved_env` to `procenv`; the plan shape (`program, args, env, files`) becomes M0-04's bootstrap plan; the "only plainly interactive invocations are integrated" rule (`-c`, `-File`, `--norc` → no integration) stays. |
| `src/auth.rs`, `src/marker.rs` | 1,905 | Retire (rekey-at-hello, OSC 7711 verbs). |
| `tests/live/harness.rs` | 1,063 | Port to the kernel contract suite: hermetic home (`USERPROFILE`/`HOME`/`APPDATA`/`LOCALAPPDATA` in a temp dir makes `$PROFILE` test-owned), `PSExecutionPolicyPreference` removed, one time budget per test (95 s), process proof by handle. |
| `tests/{piped,hygiene}.rs`, `tests/support/`, `tests/live/*` except `harness.rs` | 3,943 | Retire after M0-04's suite covers the shells; the hygiene checks (scripts parse under 5.1, LF only) port. |

Preconditions: `console-kernel` exists (M0-04) with the ported pieces; `console-mux`,
`consoled`, `integration-tests` no longer depend on it. cfg: 2 (tests). Narration: 26.

### 3.10 `crates/console-store` — keep

SQLite WAL, content-addressed blobs (`blobs/<2 hex>/<sha-256>`), "publish file, then commit row"
ordering with orphan collection at open, migrations with backup and restore (§10.1, §10.2).
Missing for v2: output chunk files per run with a line index, published before the row that
references them (§10.1 "Output"), budgets and pruning (§10.3), schema for §2. Cross checks
need a C cross compiler (`rusqlite` `bundled`): quote the error (COMMON). Keep tests:
`tests/{store,migrate,kill}.rs` (kill during writes), `examples/put_time.rs`. cfg: 0.
Narration: 2.

### 3.11 `crates/console-render` — port three modules to `console-document-view`; retire the rest

| File | Lines | Fate |
|---|---:|---|
| `src/height_index.rs` + `height_index_tests.rs` | 1,179 + 769 | **Port**: arena B+-tree sum tree, fan-out 32, epoch-stamped measurements, saturating `u64` units (§8.2 "a sum tree over cells … O(log n)"; invalidation by (revision, width, font metrics)). Key `BlockId` → `CellId`; estimate from line count and longest line (§8.2) instead of `wrapped_rows_hint`. |
| `src/viewport.rs` + `viewport_tests.rs` | 488 + 1,338 | **Port**: virtualisation, scroll anchoring, follow mode (§8.2). `subscription_window` becomes "visible live runs + visible line ranges" (§7.4 viewport-sized IPC). |
| `src/collapse.rs` | 90 | **Port**: head/tail preview for §3.4 auto-collapse beyond 2,000 lines. |
| `benches/height_index.rs` | 349 | Port. |
| `src/document/**`, `tests/document_*.rs` | 4,692 + 9,187 | Retire (client model of the v1 block document: `RowsDelta`, windows, trust epochs). Its bounded row cache and fetch damping are references for the §10.3 GUI line cache (64 MB). |

Precondition: `console-ui` moved to `console-document-view` (remote GPUI build). cfg: 0.
Narration: 21.

### 3.12 `crates/console-client` — port the core

| File | Lines | Fate |
|---|---:|---|
| `src/start.rs` | 651 | Port: connect, else start the daemon detached and retry with backoff; the daemon's instance lock decides the race (§6.8). Remove broker references. |
| `src/client.rs`, `queue.rs`, `options.rs`, `error.rs`, `lib.rs` | 1,347 | Port: blocking, runtime-free API; one reader thread; bounded queues that never block the reader; `OperationId` (§7.5); `DaemonInfo::instance_id` (§7.2). |
| `src/cost.rs` | 158 | Port with §7.2's 1 MiB frame (the 353× decode blow-up bound shrinks with it). |
| `src/fake.rs` | 329 | Port (scripted daemon for tests). |
| `src/session.rs`, `stream.rs`, `route.rs` | 1,743 | Retire (v1 session and document API); C-2.0 replaces them. |
| toy API in `client.rs` | — | Retire with the toy (step S9). |

Keep tests: `src/tests/wire.rs` (framing and ordering on a real pipe), the parts of
`routing.rs` that are not v1-typed. cfg: 0. Narration: 1.

### 3.13 `crates/console-ui` — port most; retire `session/` and two daemon files (GPUI: remote builds only)

| Module | Lines | Fate |
|---|---:|---|
| `src/terminal/` (`batch`, `element`, `metrics`, `snapshot`, `theme`, `mod`) | 2,940 | **Port** for live cells (§3.5) and the alternate screen (§5.4). Self-contained: `GridSnapshot` is plain data; feed it from the live-screen message (§7.4 kind 3). `batch.rs` cluster widths go to `console-text` (§8.2 "one Unicode width and grapheme function shared with the emulator adapter"). Facts it encodes: `force_width` counts glyphs, not cells; cell width must be the font's own advance. |
| `src/input/` (`element`, `host`, `keys`, `mod`, `mouse`, `state`) | 2,465 | **Port with change**: keep the GPUI event capture ("a key-down is encoded exactly when its propagation is stopped", IME composition exit, dead keys, AltGr rule, mouse claims, focus); output key/text/mouse/focus **events**, not bytes (§5.5, D-05); drop `console-input`. Routing per §8.3 (palette, reserved bindings, passthrough, Escape). |
| `src/blocks/` (`header`, `status`, `collapse`, `error`, `text`, `theme`, `model`, `mod`) | 4,215 | **Port** as cell chrome: header with execution number, status icon + text + colour (§3.4 "never colour alone"), exit, duration, cwd, environment tag; unverified label (§4.9); error item with fallback text for unknown kinds (§9.1); bidi/invisible-control display rules; contrast-checked theme. `model.rs` types change to `Run`/`RunStatus`. |
| `src/root.rs`, `src/lib.rs` | 1,188 | Port: window options (no activation, avoid primary display), offline default, `a11y_id` and the "`Role::Label` is named by its value" rule (§8.5). |
| `src/daemon/` minus `toy.rs`, `terminal.rs` | 4,828 | Port: connection worker, `Link` request/event halves, backoff, autostart ration (≤ 3 starts per 5 min), status line with sanitised daemon strings. |
| `src/daemon/toy.rs`, `src/daemon/terminal.rs` | 1,281 | Retire (toy; v1 session wiring). |
| `src/session/` | 4,929 | Retire (virtualised block list over `DocumentView`). The notebook view is new; archived `M1-16-session-view.md` records frame-building lessons. |
| `examples/grid_demo.rs` + `grid_demo_measure.ps1` | 923 | Keep (frame-time harness with `--display N --focus no`). |
| `tests/uia_probe.ps1` | 291 | Keep (UI Automation tree check on a real window, §8.5). |

Keep tests: `tests/{root_view,terminal_grid,input_keys,input_state,input_element,blocks}.rs`
(adapt), `tests/terminal_e2e.rs` and `tests/blocks_demo.rs` (opt-in real windows). Retire
`tests/session/**`, `tests/session.rs`, `tests/daemon.rs` toy parts. cfg: GPUI glue, allowed.
Narration: 69.

### 3.14 `crates/console-wsl` — port, deferred to M3

| File | Lines | M3 target |
|---|---:|---|
| `src/path.rs`, `src/uri.rs` | 955, 438 | Session-host side of §13.4. Caveat: §13.4 says "Translation runs inside the distribution (through the agent, using `wslpath` rules)"; these pure functions serve fallback mode and validate what the agent reports. |
| `src/quote.rs` | 406 | Per-shell quoting for drag-and-drop into the input editor (§13.4) → `console-kernel` (quoting is per shell). |
| `src/channel.rs`, `src/flow.rs` | 1,819, 433 | Session host ↔ agent relay with per-session credit (§6.10, §6.5). v1 multiplexes all sessions of a distribution over one `wsl.exe`; §6.10 starts one agent per kernel session unless Spike E part 2 shows that is too slow. |
| `src/install.rs`, `src/distro.rs` | 1,546, 115 | Checksum-verified install under a versioned name, never as root (§6.10) → session host or `console-platform`. |

Until M3: no edits. The 3 `cfg` uses move into allowed crates when it is split. Keep tests:
`tests/system.rs` (1,167; WSL-gated, skipped here). Narration: 4.

### 3.15 `crates/console-wsl-host` — retire now

`src/main.rs` (6 lines) returns `FAILURE`; skeleton for v1 WP M1-31, which committed nothing
(its branch tip equals the pre-rewrite `main`). §6.1/§14.1 name `apps/console-wsl-agent`
instead; create that in M3. Precondition: none (no dependents). Edit `default-members` in the
root manifest.

### 3.16 `apps/consoled` — port the server skeleton, retire the v1 runtime

| File | Lines | Fate |
|---|---:|---|
| `src/server.rs`, `src/conn.rs`, `src/outlet.rs` | 1,399 | Port: accept loop, idle exit (one timer, §1.5 M-09 ≤ 1 Hz), handshake, request loop, bounded outbound queue with reply headroom, kick on stream overflow, abort handle (§6.4 "No lock is held across an await"). |
| `src/hub.rs` | 1,488 | Port the client bookkeeping ("resources belong to the daemon, never to a connection", §3.10 invariant); drop toy and v1 session parts. |
| `src/control.rs`, `src/logging.rs` | 924 | Port: graceful stop on control events and signals; bounded log with single-append lines, rotation only by the lock holder (§10.1 diagnostics; §12.2 logs never contain output). |
| `src/lib.rs`, `src/main.rs` | 894 | Port CLI (`--channel`, `--foreground`, `--data-dir`, `--idle-exit-secs`, `--log-level`) and exit codes (0 stopped, 1 failed, 2 usage, 3 lock held, 4 endpoint held). Idle exit default 600 s matches §6.1. |
| `src/sessions/` (`mod`, `doc`, `events`, `ops`, `wire`, `tests`) | 2,622 | Retire (in-daemon runtime + publisher). Port the idempotency-key table from `sessions/mod.rs` (§7.5: 5 minutes). |
| `src/toy.rs` | 327 | Retire with the toy (S9). |

Manifest: drop `console-blocks`, `console-mux`, `console-pty`, `console-terminal`,
`console-shell` (§14.2). Keep tests: `tests/daemon.rs`, `tests/launch.rs` (without broker
cases), `tests/common/`, `src/conn/tests.rs`; retire `tests/sessions.rs`,
`src/conn/session_tests.rs`. cfg: 0. Narration: 18.

### 3.17 `apps/console` — keep

`src/main.rs` (311): `clap` options `--channel`, `--connect-only`, `--no-daemon`, `--data-dir`,
`--no-activate`, `--avoid-primary-display` (the last two are needed by COMMON's machine
rules). Changes: remove `broker_helper_main` (§6.8); GUI-subsystem binary with a console CLI
entry (§13.3; today console-subsystem, a `conhost.exe` appears); CLI subcommands `ls`,
`open`, `show`, `runbook`, `daemon status|stop` (§6.1, F-044). Keep `tests/e2e.rs` (opt-in).
Narration: 3.

### 3.18 `xtask` — keep; update two tables

| Module | Lines | Verdict |
|---|---:|---|
| `bootstrap.rs` | 752 | Keep (user-level tool install; M0-05 adds the Zig pin; Linux GUI apt list kept in sync with CI by a test). |
| `ci.rs` | 450 | Keep (fmt → clippy → nextest → deny → hygiene; M0-03 adds `remote`). |
| `conpty.rs` | 311 | Keep (fetch and verify the pinned pair with `System32\curl.exe`/`tar.exe` by absolute path). |
| `hygiene.rs` + `hygiene/{deps,lex,markers,oscfg,paths,policy,text}.rs` | 4,139 | Keep all nine rules; update `deps.rs` `RULES` and `oscfg.rs` `OS_CFG_ALLOW` (section 7). |

Narration: 26.

### 3.19 `integration-tests` — port the daemon harness, retire Spike A

| Part | Lines | Fate |
|---|---:|---|
| `src/harness.rs`, `src/runner.rs`, `src/raw.rs`, `src/os.rs`, `src/os/{win,unix}.rs`, `src/script.rs`, `src/bin/it_client.rs` | 2,994 | Port: real daemons on unique channels `t-<tag>-<pid>-<n>`, markers locked under a draft name, sweep that contacts only harness-shaped names, stops by request or pinned handle only; raw client for version skew and garbage; client processes in jobs. Drop the broker hook in `runner.rs`. |
| `src/shadow.rs` | 376 | Retire with the toy; replace with a document-metadata shadow (§7.4 kind 1). |
| `src/spike/**`, `tests/spike_a.rs`, `tests/spike_a/**` | 3,292 + 1,837 | Retire: judges the v1 block document. Its evidence is archived in `docs/progress/archive-v1/spikes/spike-a.md`. Precondition: M0-04's kernel suite and M0-06's fidelity suite exist. |
| `tests/scenarios.rs` | 1,820 | Port the eleven scenarios (two client processes, client loss, job teardown, reconnect matrix, crash/restart, single instance, idle exit, soak, slow/hostile, idle cost, version skew) onto v2 resources. |

Manifest: drop `console-blocks`, `console-mux`, `console-shell` (and `console-pty` if only
the spike used it). cfg: tooling. Narration: 22.

### 3.20 `benchmarks` — keep the harness

| Part | Lines | Fate |
|---|---:|---|
| `src/{baseline,cli,compare,latency,machine,report,result,runset,lib}.rs`, `src/bin/bench_compare.rs`, `build.rs`, `tests/{compare_cli,no_alloc}.rs` | 5,039 + 863 | Keep: exact percentiles, machine facts with every result (§1.5), the 10 % regression gate that refuses silent passes. Rename metric ids to §1.5's numbering. |
| `src/ipc.rs`, `benches/ipc_roundtrip.rs` | 1,945 | Keep: the transport's share of M-04. |
| `src/delta.rs`, `src/codec.rs`, `benches/codec{,_p95}.rs` | 1,696 | Retire (v1 `DocumentDelta`/toy frames); M0-02's `console-protocol/benches/` replaces them. Keep the frame-size sweep idea. |
| `baselines/windows/*.json` (34 files) | — | Delete: v1 messages and v1 metric ids, and too noisy to gate on (archived F-24: an unchanged build failed 12 of 34 metrics). |
| `M0-12-results.md` | 193 | Move to `docs/progress/archive-v1/`. |

cfg: tooling (12). Narration: 20.

### 3.21 `scripts/` and root files

| File | Verdict |
|---|---|
| `scripts/cargo-slot.ps1` (124), `scripts/cargo-slot` (4) | Keep for the bootstrap period (COMMON); retire when `cargo xtask remote` takes over (§13.5 "Scripts … at most thin wrappers around `cargo xtask`"; these wrap cargo). |
| `scripts/dev-env-probe.ps1` (55), `scripts/disk-gc.ps1` (103) | Keep with `cargo-slot.ps1`; retire together. |
| `scripts/ci-gate.ps1` (21) | Retire: `cargo xtask ci` does the same and more. |
| `Cargo.toml` | Keep. Edit `default-members` per retirement step; comments cite the deleted `CLAUDE.md` ("Resource rules", "Workspace setup"). The per-package `codegen-units` trick serves `cargo-slot`'s per-checkout isolation; keep while it is used. |
| `deny.toml` | Keep (`licenses.private.ignore = false` closes the M0-07 blind spot; `allow-git` for the GPUI tree). Comments cite v1 §12.2/§13.2. Zig-built artefacts (M0-05) are outside its view: their licences need a list of their own. |
| `.gitattributes` | Keep. `fixtures/** -text` is stricter than §13.5's "byte-exact fixtures `eol=lf`" and equivalent for LF fixtures. Comments cite v1 §11.4/§5.4. |
| `rust-toolchain.toml` | Keep (1.97.1). Targets list only `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`; §13.5 lists eight (incl. musl for the agent); add when built. |
| `.cargo/config.toml`, `.config/nextest.toml`, `rustfmt.toml`, `.gitignore` | Keep. |
| `.github/workflows/ci.yml` | Keep (all logic in `cargo xtask`; pushing is not authorised, so it has never run). |

---

## 4. ADRs

| ADR | Verdict | §19.1 | Spec sentence it contradicts (or why it stays) |
|---|---|---|---|
| ADR-008 shell integration (OSC 133 open channel, OSC 7711 nonce channel; Amendments A, B) | **Replace** | D-02 (Spike K's kernel protocol ADR) | §4.3 "Integration consists of a kernel channel and in-band boundary markers … carrying the `run_id` and a per-run, single-use `token` issued with `Run`"; §4.4 item 2 "The shell's own prompt and line editor are not drawn or used"; §4.4 item 8 "Nothing secret appears … in the environment of any process" (Amendment B's `CONSOLE_BOOTSTRAP_TOKEN`). Carry over: Amendment B's "Rule for security software" (now §12.3 and COMMON) and the Defender incident record; Amendment A's cmd `PROMPT` details into the Prompt-level part. |
| ADR-010 IPC protocol | **Replace** | D-07 | §7.2 "Maximum frame 1 MiB" (ADR: 4 MiB); §7.2 client kinds include `host`; §7.3 error list has `Busy`, not `INVALID_REQUEST`. Decisions 1, 3, 4, 5, 7, 8 carry over unchanged. |
| ADR-011 VT library (`alacritty_terminal` for M1–M3, ghostty behind a feature) | **Replace** | D-03 (Spike V) | §5.7 "Preferred: libghostty-vt through Console's own thin binding … Fallback: `alacritty_terminal` … the other library is not kept in the build" (ADR decision 4 keeps both; decision 7 "one screen per active block region"). Keep its defect list and measurements as evidence. |
| ADR-012 equal tier-1 platforms; local verification policy | **Replace** | D-09 | §13.1 rules 1–2 "Windows is the reference platform … Linux joins the runtime gates no later than the exit of M3, and macOS no later than the exit of M4". Its minimum-OS table moves to §21 item 8. |
| ADR-015 pinned ConPTY 1.25.261109001 | **Keep** (amend after Spike E part 1) | D-11 | Consistent with §5.8 items 1–4. M0-06 re-measures and may move the pin; v1.2 section references need updating. |
| ADR-016 GPUI pin (Zed v1.28.1, `e8bc16ac`) | **Keep** (amend after Spike I) | D-10 | Consistent with §8.1; §8.1 adds "a minimal patch on its pinned revision", which Spike I lists. |
| ADR-017 toolchain, entry points, scripts, `console-client` | **Keep** with edits | — (§13.5, F-047) | Decision 6 is moot (`console-client` is in §14.1). Decision 3 must say scripts are bootstrap-period agent tooling only (§13.5). Decision 5 (licence) is §21 item 1, open. |
| ADR-018 direct PTY bindings (no `portable-pty`) | **Keep** | supports D-11 | Fold in ADR-015's correction (`LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR \| LOAD_LIBRARY_SEARCH_SYSTEM32`, not `LOAD_WITH_ALTERED_SEARCH_PATH`); §12.2 "DLL loading … `SetDefaultDllDirectories`". |
| ADR-019 Unix runtime directory | **Keep** | — (§7.1) | Consistent with §7.1. The Linux fallback `$XDG_STATE_HOME/console/run/` is an addition the spec is silent on. |
| ADR-020 mutex name with SID hash | **Keep** (now restates §6.8) | — | §6.8 adopted it ("a named mutex … including the user's SID hash on Windows"); may be folded into a platform ADR. |
| ADR-021 segmentation rules | **Delete** | D-01 | §4.3 "Standard markers (OSC 133, OSC 7, OSC 9;9) … never create run boundaries for Full-level kernels"; §4.5 rule 4 "Console never derives a command's text, boundaries, or exit status from what is visible on screen"; §2.3 cells replace blocks. Rule 2 (prompt-level cmd: exit unknown, no inferred text) survives as §3.4 `Unknown` and §4.2 Prompt level. |
| ADR-022 one VT screen per session, cleaned at region boundaries | **Delete** (content moves to Spike V) | D-03 | §5.3 now states the decision ("the primary screen is cleared and the cursor homed. Terminal modes persist across runs"). Regions that open on the first drawing byte do not exist in v2 (§5.3 "a run's screen holds only that run's output"); its "second parser" is forbidden by §5.7. Carry the persist/reset table and the saved-cursor and `REP` edge cases into M0-05's `clean_primary` requirements. |

ADRs 009 (daemon replacement), 013 (WSL host), 014 (installer) were planned in v1 and never
written.

---

## 5. Order of deletions and ports

Rules that shape the order:

- **Additive first.** M0-02 adds C-2.0 beside the v1 items; M0-04 adds `console-kernel`; M0-05
  changes `console-terminal`; M0-06 adds `console-pty/tests/fidelity`. None of them deletes.
- **GPUI crates cannot be built on this PC** during the bootstrap period (COMMON). Any step that
  edits `console-ui` or `apps/console` waits for `cargo xtask remote` (M0-03), or is arranged so
  those crates compile unchanged. `cargo check --workspace` includes them; locally only the
  default members can be checked.
- Delete leaves before roots. Current workspace edges (normal; `d` = dev only):
  `protocol→domain`; `platform→protocol,domain`; `pty→domain`; `blocks→domain,terminal`;
  `shell→(d)pty`; `store→platform`; `render→domain,protocol`; `client→domain,platform,protocol`;
  `mux→blocks,domain,protocol,terminal,platform,pty,shell,(d)render`; `wsl→domain`;
  `wsl-host→wsl`; `consoled→domain,platform,protocol,blocks,mux,pty,terminal,shell,(d)client`;
  `console-ui→protocol,domain,render,client,input`; `console→protocol,domain,platform,ui,(d)client`;
  `xtask→pty`; `integration-tests→blocks,client,domain,mux,platform,protocol,pty,shell,consoled`;
  `benchmarks→platform,protocol`.

| Step | What | Preconditions | Green because |
|---|---|---|---|
| **S1** (now) | Retire the WMI broker: delete `spawn/broker.rs`, `SpawnMethod::Broker`, `BrokerHelper`, `spawn_detached_with`; drop five `windows` features; rewrite `tests/spawn_plain.rs`; update `console-client`, `consoled` docs/tests, `integration-tests` runner/harness/scenario 3 (expect `InsideJob` or `SKIP` under a non-breakaway job). Keep `broker_helper_main()` as a no-op returning `None` so `apps/console` compiles unchanged; remove it in S10. | none | no GPUI crate edited; all callers updated in the same change |
| **S2** (now) | Delete `crates/console-wsl-host`; drop `tokio-util` (no user). | none | no dependents |
| **S3** (with M0-05) | Delete `console-terminal/src/ghostty.rs`, the `ghostty` feature and the `ghostty-vt` workspace entry when M0-05's own binding lands; after the Spike V decision, remove the losing library. | M0-05 merged; lead confirms Spike V | only `console-terminal` uses them |
| **S4** (as each lands) | Create `console-text` (from `console-ui/src/terminal/batch.rs` clusters + `console-blocks/src/history/wrap.rs`), `console-document-view` (from `console-render` height index, viewport, collapse, with their tests and bench), `console-session` + `apps/console-host` (from `console-mux/src/session`), `console-sync`. Copy, do not move: the old crates keep compiling. | C-2.0 (M0-02) for `console-session`/`console-sync` | additive |
| **S5** | Delete `integration-tests/src/spike/**`, `tests/spike_a.rs`, `tests/spike_a/**`; drop the crate's `console-blocks`, `console-mux`, `console-shell` deps. | M0-04 kernel suite and M0-06 fidelity suite exist | leaf target |
| **S6** | Delete `benchmarks/src/delta.rs`, the v1 parts of `src/codec.rs`, `benches/codec{,_p95}.rs`, `baselines/windows/*`; rename metric ids. | M0-02 codec bench exists | leaf |
| **S7** | `consoled`: serve C-2.0 messages; delete `src/sessions/`; drop `console-blocks`, `console-mux`, `console-pty`, `console-terminal`, `console-shell`. The toy stays. | C-2.0; `console-session` + `apps/console-host` can start a kernel session (or the daemon has no kernels yet: §17 M0 needs only the skeleton) | `console-ui` still compiles against v1 client types; it loses the v1 terminal at run time only |
| **S8** | Delete `console-mux`, then `console-blocks`, then `console-shell`. | S5, S7; ports of S4 and M0-04 hold their tests | no dependents left |
| **S9** | Retire the toy everywhere: `consoled/src/toy.rs` + hub parts, `ipc.proto` `Toy*`, `console-client` toy API, `console-ui/src/daemon/toy.rs` + root/status uses, `integration-tests/src/shadow.rs` + script steps, `benchmarks` toy frames. | v2 document-metadata stream (§7.4 kind 1) served by `consoled`, so scenarios 1–11 can move onto it; remote GPUI build | one change across all users |
| **S10** | `console-client`: C-2.0 session/document API; delete `session.rs`, `stream.rs`, `route.rs`. `console-ui`: delete `session/`, `daemon/terminal.rs`; use `console-document-view`; send key events (drop `console-input`); `blocks/` → cell chrome. `apps/console`: remove `broker_helper_main`. | C-2.0; remote GPUI build | GPUI crates checked remotely |
| **S11** | Delete `console-render`; move `console-input`'s encoders into `console-terminal` and delete `console-input`. | S10; M0-05 merged (it owns `console-terminal`) | no dependents |
| **S12** | Delete `proto/console/v1/session.proto`, v1 parts of `convert.rs`, `console-domain/src/{block,session}.rs`, v1 parts of `model.rs`, `ResourceId`/`BlockId`/`TerminalSessionId`. | S7–S11 | no users |
| **S13** | `xtask` hygiene: `dep-direction` table per §14.2 and `os-cfg` allow-list per COMMON (section 7). | S8 (else "daemon must not depend on `console-pty`" fails on `main`) | rule changes only |
| **S14** (M3) | Split `console-wsl` (section 3.14); create `apps/console-wsl-agent`. | Spike E part 2 | — |

---

## 6. Workspace dependencies

| Dependency | Verdict | Reason |
|---|---|---|
| `ghostty-vt` 0.9.0 | **Drop** (S3) | §5.7 own binding; build-time network and CDLA-Permissive-2.0 licence failure. |
| `tokio-util` | **Drop** (S2) | No manifest uses it. |
| `alacritty_terminal` `=0.26.0` | Keep until Spike V | §5.7 fallback; drop if libghostty-vt wins. |
| `base64` | Keep for now | Users: `console-shell`, `console-mux` (dev). Drop after S8 unless the kernel channel encoding (M0-04) needs it. |
| `subtle`, `getrandom`, `sha2` | Keep | Per-run tokens (§4.3), daemon instance id (§7.2), pipe-name SID hash, blob ids. |
| `memchr` | Keep | Marker scanner. |
| `unicode-segmentation`, `unicode-width` | Keep → `console-text` | §8.2 one width/grapheme function for emulator adapter and GUI. |
| `windows` 0.62 | Keep | Drop features `Win32_System_{Wmi,Com,Ole,Variant,Memory}` from `console-platform` (S1). |
| `rusqlite` (`bundled`) | Keep | §10.1 SQLite (WAL). Blocks cross checks without a C cross compiler. |
| `gpui`, `gpui_platform` (rev `e8bc16ac`) | Keep | ADR-016, §8.1. |
| `async-channel` | Keep | GUI worker wake-ups (already in GPUI's tree). |
| `criterion` 0.7 | Keep | 0.8 needs a C compiler through `alloca` (breaks cross checks). |
| `prost`, `prost-build`, `protox`, `bytes` | Keep | D-07, §13.5 (no `protoc`). |
| `tokio`, `tracing`, `tracing-subscriber`, `thiserror`, `anyhow`, `clap`, `uuid` (v7), `rustix`, `libc`, `proptest`, `tempfile`, `serde`, `serde_json`, `toml` | Keep | Standards of §14.3; `toml` also for §10.6 configuration; `serde_json` for CROP (§9.1). |
| Workspace crate entries `console-blocks`, `console-mux`, `console-render`, `console-shell`, `console-input`, `console-wsl` | Drop with their crates (S8, S11, S14) | — |
| `consoled` as a library dependency | Keep the pattern | The integration harness reads exit codes and log constants. |

---

## 7. `xtask` subcommands and hygiene rules worth keeping

Subcommands: `bootstrap`, `ci`, `conpty`, `hygiene` — all kept. M0-03 adds `remote`, M0-05 adds
`vt`. `ci` keeps its rule that xtask has no `tests/` directory (Windows cannot relink a running
`xtask.exe`).

Hygiene rules (all nine kept; they cover §13.5's list):

| Rule | Keep | Change |
|---|---|---|
| `symlink`, `case-collision`, `windows-name`, `path-length` (140), `line-endings` | yes | — |
| `unfinished` (`todo!`, untagged `unimplemented!`, unjustified `#[ignore]`) | yes | — |
| `policy-override` (no `-ExecutionPolicy`/`-ep`, `Set-ExecutionPolicy`, `-EncodedCommand`) | yes | Extend with WMI process creation (`Win32_Process` + `Create`) so §6.8 is checked mechanically. |
| `os-cfg` | yes | `OS_CFG_ALLOW` (`hygiene/oscfg.rs:35`) → `console-platform/`, `console-pty/`, `apps/console-wsl-agent/`, `console-ui/` and `apps/console/` (GPUI glue), `xtask/`, `benchmarks/`, `integration-tests/`; remove `console-wsl/` (after S14), `apps/console-wsl-host/`, `console-shell/tests/` (→ `console-kernel/tests/` if M0-04's suite needs it). |
| `dep-direction` | yes | `RULES` (`hygiene/deps.rs:58`) → §14.2: `consoled` must not reach `console-terminal`, `console-pty`, `console-session`; only `console-terminal` may depend on the emulator libraries; `console-ui` must not reach `console-terminal`, `console-pty`, `console-store`, `console-session`; `console-domain`/`console-protocol` no I/O; `console-wsl-agent` must not reach `console-terminal`. Replace v1 subject names (`console-blocks`, `console-mux`, `console-shell`, `console-integrations`, `console-wsl-host`). |

---

## 8. Facts for the spikes

Numbers from the archived reports (`docs/progress/archive-v1/`); unless stated: Windows 10
Home 22H2 build 19045, AMD Ryzen 5 5600X (12 threads), 16 GB, dev profile, **machine in use,
indicative only**.

### 8.1 Spike K — kernel loops (sources: `spikes/M1-06-shells.md`, `M1-15-rekey.md`, `spike-a.md`, ADR-008)

- **Shells here:** pwsh 7.5.13 as a .NET global tool (`C:\Users\phili\.dotnet\tools\pwsh.exe`,
  a launcher; the shell runs as `dotnet.exe`), PSReadLine 2.3.6; Windows PowerShell
  5.1.19041.1, PSReadLine 2.0.0; Git Bash 2.42.0.2 = bash 5.2.15 MSYS2
  (`C:\Program Files\Git\bin\bash.exe`, a launcher); cmd 10.0.19041.4355. zsh, fish absent.
  vim and less from `C:\Program Files\Git\usr\bin`; Neovim 0.12.6 installed 2026-11-15.
- **PowerShell launch:** `-NoExit -Command <text>` after the user's own arguments. Profiles
  load **exactly once, before the text**, in 7.5 and 5.1. The text travels as one argument:
  v1 kept it free of `"`, here-strings, and trailing comments, and stripped comment lines; it
  must parse on 5.1. The text becomes `Get-History` entry 1. Constrained language mode: v1's
  text returns at once (untested).
- **Defender (binding facts):** a launch with `-NoProfile` plus inline text that loaded the
  profile files was classified `Trojan:Win32/ClickFix.ZZI!MTB` (candidate constructs in it,
  never isolated: nested `[powershell]::Create().AddScript().Invoke()`, dot-sourcing a run-time
  path, `Clear-History`, the combination with `-NoProfile`); `CreateProcessW`
  failed with "Access is denied" for both PowerShells; 27 test sessions refused at 21:49 on
  2026-11-14 (2 detections, 10 command lines; nothing executed or quarantined). No variant was
  tried. The `-NoExit -Command <text>` form then ran in 12 recorded windows (single tests and
  full suites, 2026-11-14 23:22 to 2026-11-15 00:07) and in Spike A's full runs with **no**
  detection.
- **Execution policy:** effective `RemoteSigned` here (pwsh: LocalMachine scope; 5.1:
  CurrentUser); the agent harness sets `PSExecutionPolicyPreference=Bypass`, which tests must
  remove. Under `-ExecutionPolicy Restricted` (test only): 5.1 prints one refusal and
  integrates; 7.5 first asks "Do you want to run software from this untrusted publisher?" for
  PSReadLine's `format.ps1xml` (default: no), then runs without PSReadLine.
- **Process ids:** only Windows PowerShell's `$PID` equals the spawned process id; Git's
  `bin\bash.exe` and the .NET-tool pwsh are launchers that stay alive as parents (holding the
  start-up environment), and MSYS2 numbers processes itself.
- **Exit status as each shell reports it:** Ctrl-C (`0x03`) during a command: pwsh and 5.1
  exit 1 (`E;1`), bash 130, cmd prints `^C`; on a line being edited: no command. v1
  PowerShell rule: 0 when `$?`; `$LASTEXITCODE` (compared by object reference) when a native
  program in this line left a non-zero code; else 1. A non-advanced function leaves `$?` True
  unless it throws (measured on 7.5.13 and 5.1).
- **Cursor-position requests:** the pinned console host sends `ESC[6n` whenever PowerShell,
  PSReadLine, or MSYS2 bash reads the cursor after pass-through output: 12 requests for 6
  prompts. Unanswered: round trip 512–524 ms (median 524); answered: 13–21 ms. Once, unanswered,
  3 typed characters were lost and the session hung > 120 s. The session host must answer
  DSR 6 from its emulator at once.
- **Clear-Host:** the console host turns `SetBufferContents` into a clear only for images
  named `pwsh.exe`/`powershell.exe`; the .NET-tool pwsh (image `dotnet.exe`) produces a
  7,921-byte repaint without ED 2/3; 5.1 produces `ESC[6n ESC[1;1H ESC[1;1H ESC[H ESC[2J
  ESC[3J` (27 bytes). v1 wrapped `Clear-Host` to append `ESC[H ESC[2J ESC[3J`.
- **Git Bash start-up:** bash reads `/etc/bash.bashrc` itself before `--init-file`; login
  emulation reads `/etc/profile`, which sources it again; user files once. Git Bash exports
  `PS1`. bash < 4.4 needs a `DEBUG` trap (forced on 5.2 only); `PIPESTATUS` survives
  `PROMPT_COMMAND` only as an array (bash ≥ 5.1).
- **Secrets in the environment leak:** to everything a PowerShell profile starts, to
  `/etc/bash.bashrc`/`/etc/zshenv`, to launcher shims, and on Linux/macOS to every same-user
  process through `/proc/<pid>/environ` / `ps e` for the process's life. v1's proposal for an
  inherited descriptor (fd 3, `CONSOLE_NONCE_FD`) notes: `/proc/<pid>/fd/3` is readable by the
  same user until the shell reads it, so "the shell read nothing" must burn the value.
- **Cryptographic random in shells** (v1 rekey; useful if a script must make tokens):
  PowerShell `[System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes(byte[16])`
  (5.1 and 7); bash ≥ 5.1 `SRANDOM` ×4 only where `/dev/urandom` is readable, older bash 16
  single-byte `read`s from `/dev/urandom`; zsh `read -k 16 -u 0`; fish `od -An -tx1 -N16
  /dev/urandom` (one fork).
- **cmd:** no start-up file; `/K <dir>\console-init.cmd` (`@chcp 65001>nul`); `console-pty`
  refuses `.bat`/`.cmd` as the program and passes cmd arguments as data. `PROMPT` value used by
  v1: `$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$P$G$e]133;B;aid$Qcmd;level$Qprompt$e\`.
  A user `PROMPT` with OSC 133/9;9 had them removed (best effort). With user `/K` arguments the
  session stays in the OEM code page.
- **fish (unverified):** `--features no-mark-prompt` (documented from 4.0.6); fish ≥ 4.3 sends
  OSC 7 at every prompt and cannot be told not to; user `conf.d` snippets may run before a
  vendor snippet.
- **Code page:** new ConPTY sessions start in OEM 850 here; only an attached process can set
  65001.
- **Hermetic tests:** pointing `USERPROFILE`, `HOME`, `APPDATA`, `LOCALAPPDATA` at a temp
  directory makes `$PROFILE` (Documents) test-owned; shells reached a first prompt in 1–3 s;
  machine stalls of up to a minute happened under load, so v1 used one 95 s budget per test.
- **In-box ConPTY + Git Bash:** an OSC terminated by `ESC \` was consumed and the `\` printed,
  so bash never announced itself.

### 8.2 Spike V — emulator library (source: `spikes/M0-03-vt.md`, ADR-011, ADR-022)

- **Conformance behind the adapter:** `alacritty_terminal` 0.26.0 49/52 (fails: emoji ZWJ
  width 6 cells, CPR in origin mode, narrowing scrolls rows off although blank rows are free);
  libghostty-vt 1.0.1 46/52 (fails: ED 2 discards rows, no ED 3 notification, resetting 1003
  leaves 1002 on, answers colour query after a set, DECRQSS, XTGETTCAP). Property test 300
  random streams per run, any split, both pass; scanner-vs-raw differential 600 streams.
- **Memory, 1,000 screens 80×24:** create 46.9 µs vs 11.1 µs each; idle 2,104 MiB commit /
  98 MiB working set vs 1,528 / 16; after 42 lines each 4,023 / 1,984 vs 1,528 / 28. One
  alacritty screen: 2.1 MiB commit (2 MiB sync-update buffer), 0.1 MiB resident; +1.9 MiB
  resident once it scrolls (1,000-row cache at 80 columns). 100,000 lines with harvesting:
  alacritty +2.2 MiB once, ghostty 0.
- **Throughput (dev profile, adapter at opt-level 0; lower bounds, not a comparison):** plain
  4.6 vs 5.0 MiB/s; SGR-heavy 7.3 vs 7.2 MiB/s. Scanner alone: 14,991 MiB/s plain, 165 MiB/s
  SGR-heavy. M-08 needs ≥ 50 MB/s end to end.
- **alacritty defects worked around (each pinned by a test):** split UTF-8 drops a character;
  panic at 4,096 kitty keyboard pushes; ED 1 on row 2 keeps row 1; erased wide-char half
  leaves an orphan; `CSI ? u` reports the stack top; DECRQM 2026 always "reset"; no OSC string
  limit (grows with input); no zero-width-per-cell limit; no title/hyperlink limit; 2 MiB
  sync buffer per parser; missing DECSET 47/1047/1048/9. Adapter limits: OSC 1 MiB, title
  1,024 chars, hyperlink 4,096 B, 32 zero-width chars per cell, keyboard stack 4,095; screens
  2..1000 × 1..500; `feed` stops at 4,096 waiting rows; pieces of 1,024 bytes.
- **libghostty-vt build:** Zig 0.17.x and network on the first build; 6 min 20 s; about
  1.2 GB per target directory; Windows MSVC links with `link.exe`; cross build for
  `x86_64-unknown-linux-gnu` from Windows failed at a symlink step (`PermissionDenied`: needs
  Developer Mode or elevation); `aarch64-apple-darwin` check passes with a prebuilt
  XCFramework. Zig 0.17.1 is still at `%LOCALAPPDATA%\console-tools\zig-0.17.1\` (399 MB) plus
  its 96 MB zip.
- **libghostty-vt API:** handle `!Send + !Sync`; no call hands out or clears scrollback (the
  spike set the byte limit to 0 and back); rows read cell by cell; C ABI declared stable from
  1.0; the third-party binding ships generated `bindings.rs`, published 2026-11-14 by
  `gpui-cn`, "macOS is the only supported runtime".
- **Probe differences:** DA1 `CSI ? 6 c` vs `CSI ? 62 ; 22 c`; DA2 `CSI > 0 ; 2600 ; 1 c` vs
  `CSI > 1 ; 10 ; 0 c`; XTVERSION none vs `DCS > | libghostty ST`; U+2764 U+FE0F 1 vs 2 cells;
  U+00AD 0 vs 1 cell. The GUI's `unicode-width` must agree with whichever library wins (§8.2).
- **Scanner rules that hold:** an OSC ends only at BEL or `ESC \` (also CAN/SUB cut it); never
  at raw `0x9C`, which occurs inside UTF-8 (`本` = `E6 9C AC`) in OSC 9;9 paths and titles. One
  `CAN` replaces each removed sequence. Unchecked: the VT library's own `0x9C` handling for
  OSCs it receives.
- **ADR-022 clean sequence (for `clean_primary`):** save cursor, reset attributes, reset
  scroll region, erase display, restore cursor, reset origin mode, home, save cursor. Persist:
  input modes, kitty stack, pen, cursor style, charsets, tab stops, insert/auto-wrap/LNM,
  title stack. Known differences from a new screen: saved-cursor slot points at (0,0) with the
  boundary's pen; `REP` repeats the last character before the boundary. ED 2 drops visible
  rows (keeps history), ED 3 clears history (xterm behaviour).
- **musl:** neither library was ever compiled for musl; by §14.2 the agent needs no emulator.

### 8.3 Spike E part 1 — ConPTY fidelity (sources: `spikes/M0-04-conpty.md`, `M1-07-round2.md`, `spike-a.md`, ADR-015)

- **Pin:** NuGet `Microsoft.Windows.Console.ConPTY` 1.25.261109001 (MIT, 2026-11-11), `.nupkg`
  SHA-256 `3d77f535…6f09`; x64 `conpty.dll` `e971856f…f492`, `OpenConsole.exe` `b17e48b0…a775`;
  arm64 hashes pinned, never executed. A 1.26.261109003-preview existed (not stable).
- **Pass-through (child writes `<<B>>`+seq+`<<A>>`):** pinned: OSC 133 A/B/C/D, OSC 7, OSC 9;9,
  OSC 8, OSC 0/2, OSC 52, private OSC (30 B and 2 KiB), APC kitty (30 B, 4 KiB), DCS, DEC 2026,
  2004, 1049 h/l, kitty keyboard push/query, SGR truecolor, UTF-8: **all exact, also split
  across two writes**. In-box (conhost 10.0.19041.1): unknown sequences arrive **early** (ahead
  of preceding text), split ones are **lost**, APC/DCS payloads printed as text, titles
  re-emitted, `1049h` loses preceding text (or, if a frame paints between writes, the sequence).
- **Line ends:** bare LF → CR LF on both; pinned: a write starting with LF gets an extra CR
  (`CR | LF` → `CR CR LF`).
- **Load (10,000 lines, 20,000 OSC 133 markers, 903,502 bytes):** pinned 20,000/20,000 in order,
  every line exactly between its markers, also with 4,096-byte writes; in-box 0/10,000 lines
  between their markers, and 94 markers lost with 4,096-byte writes.
- **Start-up noise:** pinned `\e[1t\e[c\e[?1004h\e[?9001h` at creation (DA1 query; win32-input
  -mode requested), not waiting for the DA1 answer; first child byte 19–41 ms after spawn.
  In-box: nothing, then `\e[2J\e[m\e[H\e]0;<exe path>\a\e[?25h` with the first frame and a full
  repaint after each resize.
- **Resize:** pinned host sends `\e[6n` after every resize and holds the resize **505–523 ms**
  unless answered (then 11–22 ms); in-box 10–11 ms.
- **Input:** `0x03` → `CTRL_C_EVENT` on both (0.2 ms pinned, 15 ms in-box); win32-input-mode
  records understood by pinned, dropped by in-box. `ConptySession::spawn` must clear the
  process-wide "ignore Ctrl-C" attribute (`SetConsoleCtrlHandler(NULL, FALSE)`), else children
  of a `CREATE_NEW_PROCESS_GROUP` process never get Ctrl-C.
- **Close/kill/drop:** `ClosePseudoConsole` pinned 0.1 ms (child gone 1.2–2.3 ms); in-box 4.8–7.0
  ms and **blocks while nobody drains output** (> 4 s). Grace for a stuck `CTRL_CLOSE_EVENT`
  handler 5.0 s. `TerminateJobObject` ends child and grandchild in < 1 ms. 0 console hosts left
  in every case. Pinned: **closing only the input pipe ends the session** (`0xC000013A`); the
  output stream does not end when the child exits (wait on the process handle). Kill exit code
  `0xE04B494C` (`console_pty::KILL_EXIT_CODE`); typed Ctrl-C `0xC000013A`.
- **Throughput, 100 MiB plain text:** pinned 175–205 MiB/s; in-box about 3 MiB/s (60× lower);
  pipe buffer size irrelevant.
- **Loading:** `LoadLibraryExW(<dir>\conpty.dll, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
  LOAD_LIBRARY_SEARCH_SYSTEM32)`; `conpty.dll` falls back to `conhost.exe` if `OpenConsole.exe`
  is missing and **caches that for the process**, so the host's presence is checked at load and
  before every spawn.
- **New session state:** code pages 850/850 (OEM), output mode `0x7` (VT already on).
- **With real shells (Spike A `s_sequences`, run `dfb8419e`):** OSC 133, 7, 9;9, private OSC,
  DEC 2026, OSC 52, kitty query: **exact** on pinned for pwsh, 5.1, Git Bash, cmd; **early** on
  in-box for all four.
- **Fetch:** `cargo xtask conpty` uses `System32\curl.exe` and `System32\tar.exe` by absolute
  path (Git Bash's GNU `tar` cannot read zip). Not measured: Windows 11 in-box, ARM64, kitty
  shared-memory graphics, `PSEUDOCONSOLE_*` creation flags.

### 8.4 Spike H — session hosts, detachment, survival (sources: archived WP reports M0-02, M0-11, M0-12, M1-17, M1-23, M1-26; STATUS F-31, F-49, F-58, F-61)

- **Jobs on this PC:** cargo-nextest puts each test in a job with flags `0x800`
  (`BREAKAWAY_OK`, no kill-on-close); `cargo` adds an outer job `0x2000` (`KILL_ON_JOB_CLOSE`,
  no breakaway). So **from anything cargo starts, `CREATE_BREAKAWAY_FROM_JOB` leaves the
  process in cargo's job.** v1 escaped through the WMI broker, which §6.8 forbids; the spec's
  fallback is an installer-registered scheduled task. Spike H must test survival from a
  launcher that is outside cargo's kill-on-close job, or report `InsideJob`.
- **Windows ends the members of a closed kill-on-close job with exit code 0:** exit 0 does not
  prove a clean stop; the daemon's "stopped" log line does.
- **Elevation:** agent shells run at **High** integrity (re-read by this WP on 2026-11-15:
  `Mandatory Label\High Mandatory Level`). Every job, peer-check, and permission result so far
  comes from an elevated token; §12.4 says Console never runs elevated.
- **Daemon (M0-11, 9 runs):** connect-to-ready after a crash 64–173 ms; reconnect to a running
  daemon, connect to first reply, p95 0.38–0.79 ms; 16 simultaneous starts → 1 served, 15 exit
  code 3; idle exit at 1,011–1,027 ms with a 1 s setting; idle CPU 0.000 ms over 60 s; soak of
  2,000 connect/subscribe/disconnect cycles from 4 processes in 712–938 ms with handles 116 →
  116, threads 5 → 5, working set +172 to +288 KiB; a good client next to 1,500 garbage
  connections and a never-reading subscriber: p95 0.23–0.31 ms. Of 1,000 pipelined requests
  written before the client exited, exactly 297 were applied every time, never half of one.
- **IPC hop cost (M0-12, F-31):** named-pipe ping p95 18–27 µs; keypress echo p95 28–32 µs;
  connect + handshake p95 0.1–0.3 ms; 64 KiB stream 240–270 MB/s, bound by protobuf decode.
  Codec (M0-08): 24-row delta encode+decode p95 28–41 µs; about 3 ms encode and 4.5 ms decode
  per MiB. Against §1.5 M-04 (≤ 1 ms for Console's hops) an extra daemon↔host pipe hop costs
  tens of microseconds; payload size dominates.
- **In-daemon sessions (M1-17, M1-26):** keystroke echo 3–4 ms while another session floods;
  PowerShell prompt to prompt 5–6 ms; idle cmd session 0 ns CPU in 3 s; window to prompt
  107 ms and Enter to echo 21 ms (cmd, end to end). Four threads per session (worker, reader,
  writer, waiter); input queue 1 MiB; about 1 MiB unparsed output before the reader pauses;
  per-session memory ceiling 256 MiB (v1 deviation, nothing spilled). Forced end 1.006 s after
  request with a 1 s grace; daemon shutdown bounded at 4.5 s inside Windows' 5 s console-close
  limit. Slow subscriber: 1.10 MB measured, 8.2 MiB worst case.
- **Unix:** never run here. `prove_identity` is unimplemented (detached-daemon crash prints
  `SKIP`); the SIGHUP-survival test is POSIX-only and skipped.
- **Peer check:** the Windows check starts from `GetNamedPipeClientProcessId` (PID-based); the
  DACL is the real barrier. Unverified: whether a non-elevated daemon can read an elevated
  client's token.
- **PID reuse:** a parent-link walk once matched the person's game launcher; a parent link
  counts only if the child is not older than the parent (`console-pty/tests/shared/proctable.rs`).
- **WSL:** `WslService` stuck in StopPending since the 2026-10-17 boot; every `wsl.exe` call
  hangs (> 20 s). WSL work is compile-only until a reboot.

### 8.5 Spike I — GPUI text input and accessibility (sources: `spikes/M1-14-input.md`, `M0-07-gpui.md`, `M1-05-grid.md`, `M1-11-blocks.md`, `M1-16-session-view.md`; STATUS F-44, F-50)

Read from the pinned GPUI source (`e8bc16ac`); nothing was tried on a real keyboard.

| # | Not reported by the pinned GPUI | Consequence for §5.5/§8.4 |
|---|---|---|
| G1 | modifier side (five booleans) | per-side Option-as-Meta impossible; kitty reports name the left key |
| G2 | scan code, virtual key, keypad/extended flags | win32-input-mode cannot be produced; DECKPAM never applies on Windows/macOS |
| G3 | Linux keypad digits/Enter/cursor (`KP_` stripped) | only `KP_Add` … `KP_Begin` recognisable |
| G4 | Pause, Scroll Lock, Print Screen, Num Lock, `VK_CLEAR` on Windows | no event at all; `Ctrl+Break` cannot be sent |
| G5 | modifier keys as keys | derived from state changes |
| G6 | Num/Scroll Lock state | `num_lock` always false |
| G7 | AltGr as a state (Windows reports Ctrl+Alt) | Windows Terminal's rule used: Ctrl+Alt producing a char > U+0020, ≠ U+007F, is AltGr |
| G8 | dead keys not flagged | dead key on the AltGr layer (Windows) or any dead key on macOS under kitty report-all-keys is encoded as a key |
| G9 | shifted digits/punctuation lose base key and Shift | kitty `Ctrl+Shift+2` → `CSI 64;5u` instead of `CSI 50;6u` |
| G11 | **Windows uses IMM32, not TSF** | §8.4 "TSF on Windows" not met; voice typing / handwriting panel unverified |
| G12 | wheel delta multiplied by lines-per-notch | one notch = 3 reports by default |
| G16 | X11/Wayland compose under Control never ends | the chord is lost |
| G17 | held buttons after two were held together | a lost release can leave a button claimed |

- Key-up is reported for ordinary keys on all three backends. A stopped key-down delivers no
  text on any backend ("one source of text" rule). `unmark_text` commits on macOS, discards on
  Linux, never called on Windows.
- **Build (M0-07):** pinned GPUI compiles on Rust 1.97.1; first `check -p console-ui` 1 m 30 s
  (+0.50 GB); first test build 2 m 07 s (+0.76 GB, peak build RAM 2.97 GB, free RAM fell to
  0.31 GB at 7 jobs on 16 GB); `console.exe` dev 13.87 MB; idle app 51 MB working set. GPUI is
  compiled once per feature set (`test-support`), so use one package selection for all UI
  gates. macOS needs `font-kit` and full Xcode (`xcrun metal`) unless `runtime_shaders`;
  Linux needs the `wayland`/`x11` features (they also bring `accesskit_unix`).
- **Accessibility:** Windows verified at runtime through UI Automation from another process
  (tree 0.63–0.78 s after start); an element enters the tree only with an id **and** a role;
  `Role::Label` is named by its **value**; the headless test platform builds no tree; macOS and
  Linux present in source only. No live-region setter at this revision (a custom element with
  `Live::Polite` is possible, untested). Real-window check (M1-11): six headers as
  `ControlType.Group`, 34 action buttons, notice, error block read correctly, window opened
  unfocused on the secondary display, 1.78 s whole test.
- **Rendering (M1-05):** 80×24 grid frame build p50 1.4–1.8 ms; 200×60 p50 6.9–9.2 ms
  (UI-thread time, dense content). No change → 0 repaints in 8 s. Idle CPU 0.6–1.9 % of one core
  (one unexplained 11.5 % sample): the pinned `gpui_windows` vsync thread wakes every compositor
  frame (165 Hz primary display here) — against §1.5 M-09 "GUI < 1 %". Inactive windows are
  capped near 30 fps (`inactive_frame_interval`). `force_width` counts glyphs, not cells, and
  corrects drift only above 1 px; DirectWrite ignores bidi levels; a fallback font changes a
  shaped line's ascent. Block list (M1-16, headless): steady frame 0.8 ms at 1,000 and 100,000
  blocks; 52 vs 63 height-index node visits per frame.
- **Not run:** the human's hardware checklist (archived `M1-14-input.md` §7: W-6, W-7 for IME,
  voice typing, handwriting), Narrator/NVDA speech, any Linux/macOS backend.

---

## Appendix A. Unmerged local branches

`main` was rewritten on 2026-11-15 (commit trailers; `backup/pre-trailer-rewrite` keeps the old
tip). 13 local branches are not merged into `main`: that backup; two pre-rewrite copies of
`main` (`worktree-agent-a2922ee32a2c7be19` and `…a8cf9a9ba609fe22e`, the M1-30/M1-31
worktrees, with **no** commit beyond the pre-rewrite tip); and ten branches of v1 packages
M1-18, M1-20, M1-21, M1-22, M1-24, M1-25, M1-26, M1-27, M1-28, M1-29 (saved WIP of interrupted
workers, or pre-rewrite copies of merged work). None holds v2 work.

## Appendix B. Spec v1.2 citations per crate (to re-cite on port)

| Crate | `§` | Crate | `§` |
|---|---:|---|---:|
| `console-ui` | 646 | `console-mux` | 225 |
| `console-blocks` | 369 | `apps/consoled` | 163 |
| `console-platform` | 246 | `integration-tests` | 150 |
| `console-render` | 147 | `console-pty` | 134 |
| `console-terminal` | 125 | `console-domain` | 102 |
| `console-wsl` | 86 | `benchmarks` | 79 |
| `console-client` | 78 | `console-protocol` | 75 |
| `console-shell` | 73 | `console-store` | 62 |
| `console-input` | 51 | `xtask` | 42 |
| `apps/console` | 22 | | |

## Appendix C. How this audit was made

`git ls-files` for the inventory, `wc -l` per file, `grep` for `cfg`, WMI, policy switches,
narration and citations, manifest reading for the dependency graph (`cargo metadata --no-deps
--offline` was run once), `git branch --no-merged main` for appendix A, `whoami /groups` for
the integrity level, and reading each crate's `lib.rs`, module headers, and the files named
above, plus every ADR and archived spike report. Nothing was compiled. Scripts used are in the
session scratchpad, not the repository.
