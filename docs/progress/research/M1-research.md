# Milestone 1 research notes (scout findings; lead-maintained)

Facts gathered before M1 planning. Each section is copied into the briefs that need it.
"UNVERIFIED" items must be checked by the worker that relies on them.

## R1 — PowerShell shell integration (7.x and 5.1) · fetched 2026-11-14

- **Hooks.** VS Code wraps `prompt` (emits D, A, cwd, the original prompt, B) and wraps
  `PSConsoleHostReadLine` to emit the command text and then C. The wrap is installed only when
  PSReadLine is loaded, and the script exits unless the session is in `FullLanguage` mode.
  Without PSReadLine there is no C and no command text.
  https://raw.githubusercontent.com/microsoft/vscode/main/src/vs/workbench/contrib/terminal/common/scripts/shellIntegration.ps1
- Windows Terminal's documented sample is prompt-only (no C).
  https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration
- WezTerm documents only an OSC 7 prompt; upstream Ghostty has no PowerShell integration.
- The `PSConsoleHostReadLine` wrap is the most robust choice (inference). `-NonInteractive`
  behaviour: UNVERIFIED.
- **Command text** = the return value of the wrapped `PSConsoleHostReadLine`.
- **Exit status.** VS Code: `[int]!$global:?` (0/1 only), sent only when the history Id changed.
  Windows Terminal: 0 if `$?`; -1 if `$Error[0].InvocationInfo.HistoryId` equals the last
  history Id; otherwise `$LastExitCode`.
- **Windows PowerShell 5.1.** `` `e `` exists only from PowerShell 6: use `[char]0x1b`. 5.1 ships
  PSReadLine 2.0.0, which lacks `-Chord`. `$PSStyle` and encoding behaviour: UNVERIFIED.
- **Launch.** VS Code uses `-noexit -command` to dot-source a file, wrapped in try/catch on 5.1
  to swallow policy errors. The `Restricted` policy (Windows client default) blocks script files
  and profiles but permits individual commands, so Console's bootstrap must be **inline text**
  (spec §5.4), and dot-sourcing `$PROFILE` still obeys the policy.
  https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_execution_policies
- **Double-loading risk.** VS Code never dot-sources the profile, which implies the profile
  loads automatically with `-NoExit -Command` unless `-NoProfile` is passed. Spec §5.4's wording
  ("bootstrap that dot-sources the user's `$PROFILE`") would then load it twice. UNVERIFIED:
  the M1 worker must test both forms and choose one; record it in ADR-008.
- **Length limit.** `CreateProcessW` command line ≤ 32,767 characters; `-EncodedCommand` is
  Base64 of UTF-16LE, so about 12k script characters (inference).
- **Nonce.** VS Code passes `VSCODE_NONCE` in the environment, copies it to a global, then nulls
  the variable; any PowerShell code in the session can still read it.
- **Cwd.** VS Code uses private `633;P;Cwd=`; Windows Terminal uses OSC 9;9; WezTerm uses OSC 7.

## R4 — Windows session environment and input · fetched 2026-11-14

`T/` = https://github.com/microsoft/terminal/blob/main/

- **Environment at spawn (spec §6.6).** `CreateEnvironmentBlock(&mut env, Some(token), false)`
  returns the user's block without inheriting the caller's; free with `DestroyEnvironmentBlock`
  (`windows::Win32::System::Environment`). UNVERIFIED: that it re-reads the registry on every
  call, merges PATH, expands `REG_EXPAND_SZ`, and covers volatile keys; cargo feature name.
  Windows Terminal does **not** use it: `til::env::regenerate()` reads HKLM
  `Session Manager\Environment`, HKCU `Environment`, `Volatile Environment` and
  `Volatile Environment\{SessionId}`, expands `REG_EXPAND_SZ` in a second pass, and concatenates
  `Path`/`LibPath`/`Os2LibPath` (T/src/inc/til/env.h; called from `ConptyConnection::Initialize`
  when `reloadEnvironmentVariables` is set). The spec wording ("rebuilt from the registry … with
  PATH merged") matches the Terminal approach: implement that, test against
  `CreateEnvironmentBlock` as an oracle.
- **UTF-8 code page.** `CreatePseudoConsole` documents only `PSEUDOCONSOLE_INHERIT_CURSOR`; the
  pipes are always UTF-8. Windows Terminal sets no code page. Inference: the child or the shell
  bootstrap must call `SetConsoleCP`/`SetConsoleOutputCP` (e.g. `chcp 65001`, or
  `[Console]::OutputEncoding` in PowerShell). UNVERIFIED: whether `HKCU\Console\CodePage`
  applies under ConPTY; the code page cmd and PowerShell 5.1 start with (presumably OEM).
- **win32-input-mode.** Spec: T/doc/specs/%234999%20-%20Improved%20keyboard%20handling%20in%20Conpty.md.
  ConPTY always requests `CSI ? 9001 h`; a terminal may ignore it. Windows Terminal then sends
  every key, including key-ups, as records (`_makeWin32Output`, T/src/terminal/input/terminalInput.cpp).
  Conhost still parses plain input and synthesises keys via `VkKeyScanW`
  (T/src/terminal/parser/InputStateMachineEngine.cpp); plain VT loses Ctrl+Break, key-ups, and
  exact modifiers (inference). Paste is raw filtered text, wrapped in `ESC[200~`/`ESC[201~` only
  when bracketed paste is enabled (`ControlCore::PasteText`). IME text: UNVERIFIED.
- **AltGr.** Windows Terminal treats Ctrl+Alt as AltGr when the codepoint is > 0x20 and != 0x7f;
  LeftCtrl counts as a real Ctrl only if pressed more than 50 ms apart from RightAlt
  (terminalInput.cpp). `altGrAliasing` off suppresses character lookup for Ctrl+Alt without AltGr.
- **Ctrl+C.** Byte 0x03 becomes a Ctrl+'C' key (`WriteCtrlKey` → `HandleGenericKeyEvent`); with
  `ENABLE_PROCESSED_INPUT` it raises `CTRL_C_EVENT` and is not queued. Win32 records take the
  same path; `VK_CANCEL` raises `CTRL_BREAK_EVENT` regardless of mode.
- Not checked: whether Windows 10 19045's in-box conhost matches `main` (WP M0-04 measures it).

## R3 — WSL session host mechanics · fetched 2026-11-14 (nothing was run locally)

`W/` = https://github.com/microsoft/WSL/blob/master/src/windows/

- **Stdio of `wsl.exe --exec`.** With non-console handles the relay is a raw byte loop: no CRLF
  or UTF conversion, EOF on broken pipe, stdout and stderr on separate sockets
  (W/common/relay.cpp, svccomm.cpp, WslClient.cpp). `--exec` skips the shell; the default mode
  runs `/bin/bash -c`. `wsl.exe` reads stdin eagerly (microsoft/WSL#42094) and waits for stdin
  to close (nodejs/node#18431). UNVERIFIED: behaviour with large or fast binary streams.
- **Installing the host binary.** Writes through `\wsl$` act as the distro default user with
  umask 022 (https://learn.microsoft.com/en-us/windows/wsl/file-permissions), so the file lands
  0644 and still needs a chmod (inference). Piping bytes to
  `wsl.exe --exec /bin/sh -c 'cat >f && chmod 700 f'` does both in one step. The spec also
  forbids touching the store over `\wsl.localhost` (§10.1); prefer the pipe route.
  UNVERIFIED: robustness on locked-down distros.
- **Enumeration.** `wsl.exe --list` output is UTF-16LE without BOM; the environment variable
  `WSL_UTF8=1` switches it to UTF-8 (microsoft/WSL#4607). Columns: `*`/space, NAME, STATE,
  VERSION, padded to the longest name. Registry `Lxss\{GUID}` holds State, Version, BasePath,
  Flags, DefaultUid (W/service/exe/DistributionRegistration.cpp). On this machine:
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss` lists `Ubuntu` and `docker-desktop`,
  both `Version=2`, `State=1` (lead probe, 2026-11-14). Meaning of State values: UNVERIFIED.
- **WSLENV.** Colon-separated `NAME/flags`; `/p` path, `/l` list, `/u` Win32→WSL only, `/w`
  WSL→Win32 only (https://learn.microsoft.com/en-us/windows/wsl/filesystems). `wsl.exe` passes
  its own environment block to the service; delivery to an `--exec` process: UNVERIFIED.
  The session nonce can instead travel inside the framed channel (spec §5.4 allows "directly by
  the session host"), which avoids the question.
- **Lifetime.** `vmIdleTimeout` 60000 ms (Windows 11 only), `instanceIdleTimeout` 15000 ms
  (https://learn.microsoft.com/en-us/windows/wsl/wsl-config). When the channel closes `wsl.exe`
  exits with code 1 (W/common/interop.cpp). Pipe EOF on `wsl --shutdown` is inferred;
  keep-alive of the distro by a non-console process: UNVERIFIED.
- **Building the musl host from Windows.** cargo-zigbuild 0.24.1 (2026-11-04) ships Windows
  binaries. `linker = "rust-lld"` plus `rustup target add x86_64-unknown-linux-musl` works from
  Windows for crates with no C dependencies (https://github.com/KodrAus/rust-cross-compile), so
  Zig may be unnecessary if `console-wsl-host` stays pure Rust; aarch64 this way: UNVERIFIED.
- **The local `wsl.exe` hang.** A maintainer traced a similar hang to WslService blocked on HNS
  endpoint enumeration (microsoft/WSL#12793); a Docker Desktop link is unconfirmed. Safe
  diagnostics: `Get-HnsNetwork`, `collect-wsl-logs.ps1` (needs Administrator). Do not restart
  HNS mid-hang. This stays an open question for the human (STATUS.md Q2).

## R2 — POSIX shell integration, cmd, semantic prompts, private OSC · fetched 2026-11-14

**Licence warning (verified):** Ghostty's bash and zsh integration scripts are **GPLv3** (derived
from kitty), not MIT. kitty is GPL-3.0. Study only; never copy. VS Code's scripts are MIT.

- **bash.** VS Code launches `bash --init-file <script>`. For a non-login shell the script
  sources `~/.bashrc`; for a login shell (signalled by an environment flag) it sources
  `/etc/profile`, then the first of `~/.bash_profile`, `~/.bash_login`, `~/.profile`. Ghostty
  also sources `/etc/bash.bashrc` for non-login shells.
  https://raw.githubusercontent.com/microsoft/vscode/main/src/vs/workbench/contrib/terminal/common/scripts/shellIntegration-bash.sh
  - **Git Bash:** same form; `--login` is dropped and replaced by the flag; cwd through
    `cygpath -m`. Git for Windows generates a `~/.bash_profile` that sources `~/.bashrc` when
    only `.bashrc` exists.
  - **`133;C` hook:** `PS0` needs bash 4.4+ (Windows Terminal tutorial). VS Code uses a `DEBUG`
    trap and chains existing traps. bash-preexec supports 3.1+ (subshells off by default).
    macOS ships bash 3.2, so a `DEBUG`-trap path is needed there.
  - Pitfalls: `PROMPT_COMMAND` may be an array on bash 5.1+ (append, never overwrite); user
    `PROMPT_COMMAND` and existing `DEBUG` traps must keep working.
- **zsh.** VS Code puts four shims (`.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`) in a temporary
  `ZDOTDIR`; each sources its counterpart in the user's real `ZDOTDIR`; hooks are installed with
  `add-zsh-hook` after the user's `.zshrc`; `HISTFILE` is reset first.
  https://raw.githubusercontent.com/microsoft/vscode/main/src/vs/workbench/contrib/terminal/common/scripts/shellIntegration-rc.zsh
  Pitfalls: an `/etc/zshenv` that sets `ZDOTDIR` defeats injection; powerlevel10k instant prompt
  captures init output (interaction with markers UNVERIFIED).
- **fish.** Native OSC 133 since 4.0.0; command line on `C` since 4.0.1; `B` since 4.3.0. Emits
  `A;click_events=1`, `B`, `C;cmdline_url=`, `D;<status>`, and OSC 7.
  https://fishshell.com/docs/current/relnotes.html
  Left for Console: nonce metadata and `aid`. VS Code injects with `--init-command`, not
  `XDG_DATA_DIRS` (the spec names `XDG_DATA_DIRS` vendor config; either is a documented hook).
- **cmd.exe.** `PROMPT $e]133;D$e\$e]133;A$e\$e]9;9;$P$e\$P$G$e]133;B$e\` (Windows Terminal
  tutorial). No exit code and no `C` — matches the spec's "Partial" level.
- **Semantic prompts.** `aid` is the "current application identifier"; scripts use the shell
  PID. `D;[code]` or bare `D`; `err=` takes precedence. `133;A` options `cl=line|m|v|w`,
  `k=i|c|s|r`. `133;N` implicitly closes open commands matching `aid`. Ghostty ignores `aid`
  and `cl`. (The primary proposal was bot-blocked; read from an excerpt — verify against
  https://gitlab.freedesktop.org/Per_Bothner/specifications/blob/master/proposals/semantic-prompts.md)
- **Private OSC number.** Taken by notable terminals: 0–19, 21, 22, 46, 50–52, 66, 72, 99,
  104–119, 133, 176, 440, 555, 633, 666, 697, 701, 702, 710, 720, 776, 777, 1337, 3008, 5522,
  7501, 7770, 7777, 30001, 30101 (terminfo.dev table, Ghostty `osc.zig`, WezTerm `osc.rs`).
  **Proposal: OSC 7711** for Console's nonce-authenticated metadata. No registry exists;
  Warp's numbers and kitty 5113 were not checked. To be fixed in ADR-008 (M1).

## R5 — GPUI APIs for terminal rendering and input at the pinned revision · read from source 2026-11-14

`Z` = `~/.cargo/git/checkouts/zed-a70e2ad075855582/e8bc16a/crates`.

**Licence warning (verified in the manifests):** `Z/terminal_view` and `Z/terminal` are
**GPL-3.0-or-later**. They may be read to learn which *GPUI APIs* exist, but no code, structure,
or key tables may be copied or adapted from them. `gpui`, `sum_tree`, and `gpui_tokio` are
Apache-2.0. Console's rendering and key encoding are written independently against the
Apache-2.0 GPUI API and the public xterm/kitty protocol documents.

GPUI API facts (Apache-2.0 crates):

- **Text.** `window.text_system().shape_line(text: SharedString, font_size: Pixels,
  runs: &[TextRun], force_width: Option<Pixels>) -> ShapedLine` (`Z/gpui/src/text_system.rs:672`);
  `ShapedLine::paint(&self, origin, line_height, TextAlign, align_width: Option<Pixels>, window,
  cx) -> Result<()>` (`Z/gpui/src/text_system/line.rs:108`). `force_width` pins glyphs to a cell
  grid. Font metrics: `cx.text_system().resolve_font(&font)`, `.advance(font_id, font_px, 'm')`,
  `em_advance` (`text_system.rs:441`).
- **Quads.** `window.paint_quad(fill(bounds, color))` (`Z/gpui/src/window.rs:4934`, `fill` :8124).
- **Custom elements.** `Element` trait at `Z/gpui/src/element.rs:52` with `RequestLayoutState`,
  `PrepaintState`, `id()`, `source_location()`, `request_layout(&mut self,
  Option<&GlobalElementId>, Option<&InspectorElementId>, &mut Window, &mut App) -> (LayoutId,
  Self::RequestLayoutState)` :74, `prepaint` (+ bounds, state) :84, `paint` :96. The simplest
  custom painter is `canvas(prepaint: FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> T,
  paint: FnOnce(Bounds<Pixels>, T, &mut Window, &mut App))` (`Z/gpui/src/elements/canvas.rs:10`).
- **Virtualized lists.** `uniform_list(id, item_count, Fn(Range<usize>, &mut Window, &mut App)
  -> Vec<R>)` (`elements/uniform_list.rs:22`, `track_scroll` :686, `scroll_to_item` :150).
  `list(ListState, FnMut(usize, &mut Window, &mut App) -> AnyElement)` (`elements/list.rs:24`);
  `ListState::new(item_count, ListAlignment, overdraw)` :314; items are `Unmeasured { size_hint }`
  or `Measured` :232; `measure_all` :336, `splice` :490, `remeasure_items` :411; scrolling:
  `scroll_to(ListOffset { item_ix, offset_in_item })` :664, `scroll_by` :555, `scroll_to_end`
  :592, `set_follow_mode` :605, `logical_scroll_top` :550, `set_scroll_handler` :542.
- **Sum tree.** `pub struct SumTree<T: Item>` (`Z/sum_tree/src/sum_tree.rs:213`), Apache-2.0,
  `publish = false`: usable only as a git dependency on the same pinned revision.
- **Focus and keys.** `.track_focus(&focus_handle)`, `.key_context(..)`, `.on_action(cx.listener(..))`,
  `.on_key_down(cx.listener(..))`; `Keystroke { modifiers, key, key_char }`
  (`Z/gpui/src/platform/keystroke.rs:18`).
- **IME.** Implement `InputHandler` (`Z/gpui/src/platform.rs:2336`) or use `ElementInputHandler`
  (`Z/gpui/src/input.rs:152`); register during paint with `window.handle_input(&focus, handler,
  cx)` (`window.rs:5641`). On Windows GPUI uses IMM32, not TSF (M0 scout) — a gap against spec
  §7.4 ("IME composition goes through TSF") to assess in M1.
- **Clipboard.** `cx.read_from_clipboard() -> Option<ClipboardItem>` (`Z/gpui/src/app.rs:1834`).
- **Frames.** `window.on_next_frame(FnOnce(&mut Window, &mut App))` (`window.rs:2922`),
  `request_animation_frame()` :2942. These run **before** draw and present. A
  presentation-complete callback was NOT FOUND (`present` at :3839 is private): M-02
  keypress-to-photon needs another measurement route (e.g. DXGI frame statistics or an external
  capture), to be designed in M1.

## R6 — ConPTY facts measured on this machine (WP M0-04, Windows 10 build 19045; pending review)

Full tables: `docs/progress/spikes/M0-04-conpty.md` and `docs/decisions/ADR-015-conpty-build.md`
(on `main` once WP M0-04 merges).

- **Pin:** `Microsoft.Windows.Console.ConPTY` 1.25.261109001, nupkg SHA-256
  `3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09`. Runs on build 19045.
  Installed by `cargo xtask conpty` into `%LOCALAPPDATA%\console-dev\conpty\<version>\<arch>`.
- **Pinned build:** every tested sequence arrives byte-exact and in order (OSC 133/7/8/9;9/52,
  private OSC, APC, DCS, DEC 2026, 2004, 1049, kitty keyboard, truecolor). Two line-ending
  effects: a bare LF arrives as CR LF, and a console write that starts with LF gets one extra CR.
- **In-box build 19045:** everything except truecolor fails — unknown sequences overtake the
  text before them, vanish when split across writes, and APC/DCS payloads are printed as text.
  This confirms the spec's MUST for a pinned build; in-box is a degraded fallback only.
- **Input:** byte 0x03 raises Ctrl-C on both builds. win32-input-mode records
  (`CSI 67;46;3;1;8;1_` between Ctrl down/up) work only on the pinned build; in-box drops them.
- **Daemon interaction:** a daemon started with `CREATE_NEW_PROCESS_GROUP` passes "ignore
  Ctrl-C" to its children; the spawn path must clear it (`SetConsoleCtrlHandler(NULL, FALSE)`).
- **Session behaviour for M1:** answer `CSI 6n` after a resize (otherwise a 510 ms delay);
  sessions start in the OEM code page; output has no EOF until `close()`; closing the input
  pipe ends a pinned session.
- **Close:** pinned 0.1 ms; in-box 5–7 ms when drained and blocks when not drained.
  `CTRL_CLOSE_EVENT` grace is 5.0 s.
- **Throughput (100 MiB plain text, shared machine):** pinned ~200 MiB/s, in-box ~3 MiB/s.
  M-06 (≥ 50 MB/s) is feasible only on the pinned build.
