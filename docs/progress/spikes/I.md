# Spike I — text input and accessibility on the pinned GPUI (spec §19.2, D-10)

Date: 2026-11-18 · WP M0-22 · Spec: §3.3, §3.5, §5.5, §8.1, §8.3–§8.5, §15.1, §19.1 D-10,
§19.2 Spike I. GPUI: Zed v1.28.1, `e8bc16ac` (ADR-016). `Z` below is
`~/.cargo/git/checkouts/zed-a70e2ad075855582/e8bc16a/crates` (Apache-2.0 crates only).

**Status: run on EC2 Windows desktop builders** (Windows Server 2025 10.0.26100.33822,
m6i.2xlarge, basic display adapter 800×600, scale 1.0; `console-runner`, standard user, Medium
integrity, interactive session; layouts and IMEs from the image: US, German, Polish
(Programmers), Swedish, Microsoft Japanese, Simplified Chinese (Pinyin), Korean). Nothing ran on
the local PC. Narrator and NVDA listening tests are manual and out of scope; what a screen
reader receives is checked through UI Automation from another process.

## What was built

| Part | Where | What it is |
|---|---|---|
| Spike app | `crates/console-ui/examples/text_input.rs`, `text_input/app.rs` | One window. **Input editor**: GPUI's input-handler path (`EntityInputHandler`: marked text drawn underlined, `bounds_for_range`, `invalidate_character_coordinates` on every composition change), exposed as an AccessKit `TextInput` with a `TextRun` child and the selection. **Live cell**: every key becomes a C-2.0 `KeyEvent` (`console_domain::input::KeyEvent`: key, action, modifier sides, AltGr, Caps/Num Lock, physical HID usage, text); a key whose text comes through the input handler (dead keys, AltGr) is sent when its text has arrived; text without a key (an IME commit, the emoji panel) is one `InputEvent::Text`; a release is sent only for a press that was sent. **Live region**: a polite AccessKit `Label`, at most one announcement per second, output in between coalesced. `--log` writes every GPUI key event with the native key message, every input-handler call, the editor state, every event the live cell would send, every announcement. |
| Key details | `text_input/keys.rs` | `GetKeyState` of the sided virtual keys (sides, AltGr = right Alt + the left Control Windows injects on layouts with AltGr, Caps/Num Lock); the key message (virtual key, scan code, extended flag) from the patched `gpui_windows`, or from a `WH_GETMESSAGE` hook for the GPUI thread only; scan code → HID table; base character via `MapVirtualKeyExW`. |
| Driver | `text_input/driver.rs`, `screen.rs`, `uia.rs` | Per case: starts the app (or Notepad, for reference cases), brings it to the foreground, switches its thread's layout or IME (`WM_INPUTLANGCHANGEREQUEST`, `WM_IME_CONTROL` for open status and conversion mode), types with `SendInput` scan codes, screenshots the desktop, lists windows that appeared (candidate windows), reads UI Automation from its own process (tree, Value and Text patterns, `LiveRegionChanged` with cached name and live setting). Writes `results.json`, the app logs and the screenshots (as base64 JSON, the files `remote run` uploads) to `target/criterion/spike-i`. Refuses to run unless the user is `console-runner`. |
| Patch | `vendor/gpui_windows/`, `vendor/patches/gpui_windows.diff`, root `Cargo.toml` | See "Patch mechanism". |

```
xtask remote run --os windows --gpui --desktop --wp M0-22 -- run -p console-ui --example text_input -- drive [--only <prefix>,...]
```

## Runs

| Run | Commit | GPUI | Cases |
|---|---|---|---|
| 20261118-174839-69c4 | 8ba2e0d | as pinned | all 22 |
| 20261118-174911-3f06 | 023288a | patched | keys, layouts, IMEs, reconversion |
| 20261118-180420-53cf | bc74b25 | patched | all 22 + 4 Notepad reference cases |
| 20261118-181212-6728 | 95f3660 | patched | emoji panel, its two variants, Notepad reference |

Evidence of each run: `target/remote/<run>/` (job log, `criterion/spike-i/results.json`, app logs
`*-log.json`, screenshots `*-png.json`, the job's own desktop screenshots).

Gates at 95f3660 (EC2): Windows `clippy -p console-ui --all-targets -- -D warnings` passes;
Linux arm64 `clippy -p console-ui --example text_input --lib -- -D warnings` passes
(`--all-targets` fails on main's `tests/blocks_demo.rs:44`, not this WP's file);
`cargo fmt --all --check` passes. The spike has no tests of its own: it is a measurement, and its
checks are the cases above.

## Results

"Pinned" is GPUI as pinned with Console's code around it; "patched" adds the `gpui_windows`
patch.

| Case | Pinned | Patched | What happened |
|---|---|---|---|
| `a11y-editor` | PASS | PASS | Tree root "Spike I" (Window, class `Zed::Window`), 11 nodes. Editor: Edit "Input editor", keyboard focus, Value "hello world", Text pattern document "hello world", selection 6..11 "world", caret 11..11 after End. Live-region node: Text, LiveSetting Polite. |
| `a11y-live-region` | PASS | PASS | 30 keys over 2.4 s → 4 announcements, gaps 1001–1010 ms; 4 UIA `LiveRegionChanged` events, all Polite, names "a", "bcdefghijklm", "nopqrstuvwxy", "zabcd". |
| `keys-us-live` | PASS | PASS | Left/right Shift, Ctrl, Alt, Win each reported with its side (US: right Alt is Alt, not AltGr). Enter HID 0x28, keypad Enter `KeypadEnter` 0x58. Keypad 1: Num Lock off → `KeypadEnd`, no text; on → `Keypad1`, "1". Keypad + → `KeypadAdd`. F13–F24 delivered by GPUI, HID 0x68–0x73. Pause, Scroll Lock, Num Lock: no GPUI event pinned (the key message was seen), delivered patched. Patched key message equal to the hook's for all 30 key-downs. Every press released once. |
| `dead-altgr-de` (live, editor) | PASS | PASS | `^` then `e` → ê, `´` then `a` → á (the dead key: GPUI gives `key_char "^"`, `prefer_character_input`, no text arrives → `KeyEvent` with empty text); AltGr+Q → @ and AltGr+E → € with `AltGr` (GPUI reports control+alt); real left Ctrl + left Alt + Q → `CtrlLeft+AltLeft`, not AltGr (Windows still types @: Ctrl+Alt acts as AltGr for the character). Editor: "êá@€@". |
| `altgr-pl` (live, editor) | PASS | PASS | AltGr+A → ą, AltGr+L → ł, Shift+AltGr+A → Ą. |
| `dead-altgr-sv` (live, editor) | PASS | PASS | `¨` then `u` → ü, AltGr+2 → @. |
| `ime-ja` (live, editor) | PASS | PASS | Composition ｎ → に → にｈ → にほ → にほｎ, inline and underlined at the caret; Space → 日本; Enter commits 日本 once. No GPUI key-down during the composition (the IME's keys arrive as `VK_PROCESSKEY`, which GPUI drops). Prediction/candidate list (`mscandui40.candidate`) top-left 13 px left of and 1–3 px below the caret. Live cell: one text "日本". The key-ups of n, i, h, o, n, Space, Enter reach GPUI without their key-downs; the live cell drops them. |
| `ime-ja-escape` (live, editor) | FAIL (1 Escape) | PASS (2 Escapes) | The first Escape closes the prediction list and keeps the composition; the second cancels it; nothing committed. Notepad does the same (reference: Escape then Enter commits "にほｎ"). Not a GPUI gap. |
| `ime-zh` (live, editor), `ime-zh-escape` | PASS | PASS | Composition z … zhong'guo, Space commits 中国 once; candidate bar 3 px left of, 4–6 px below the caret; one Escape cancels. |
| `ime-ko` (live, editor) | PASS | PASS | ㅎ → 하 → 한; Enter commits 한 and then arrives as an Enter key event (the order a terminal needs). Key-ups g, k, s reach GPUI without key-downs (dropped). |
| `ime-ko-escape` | FAIL (expected cancel) | PASS (commit) | Escape commits 한: the Korean IME's own behaviour; Notepad commits too. |
| `ime-ja-reconvert` | FAIL | PASS | Select 日本, press 変換: pinned, nothing (GPUI does not answer `WM_IME_REQUEST`); patched, the selection becomes a composition with the candidate list, as in Notepad. |
| `emoji-panel` | FAIL | FAIL; PASS with a system caret | Win+.: the "Windows Input Experience" window appears but the panel never draws and nothing is inserted. In Notepad the panel opens at the caret and Enter inserts 😊. With the app keeping a hidden Win32 system caret at its text caret (`emoji-panel-editor-caret`) the panel opens at the caret and Enter inserts 😊 (through `replace_text_in_range`); with a UI Automation client having activated GPUI's tree first (`emoji-panel-editor-uia`) it opens at the screen's right edge and inserts 😊 too. |
| `voice-typing` | INFO | INFO | Win+H opens the voice-typing panel over the app (screenshot). The EC2 desktop has no microphone; dictation was not tested. |

Not run: handwriting and the touch keyboard (no pen or touch on EC2), Narrator/NVDA speech
(manual), Windows 10 and Windows 11 client editions (the builders are Server 2025).

## Gaps

| # | Gap (evidence) | Cause (pinned source) | Fix | Prototype |
|---|---|---|---|---|
| 1 | Modifier sides, AltGr as a state, Num Lock (G1, G6, G7): GPUI reports AltGr as control+alt and no sides (`dead-altgr-*`, `keys-us-live` logs) | `Modifiers` has five booleans; `current_modifiers` reads `VK_CONTROL`/`VK_MENU`/`VK_SHIFT` only (`Z/gpui_windows/src/events.rs:1783-1797`) | **Console**, no patch: `GetKeyState` of the sided keys in the key handler (synchronised with the message being dispatched); AltGr = right Alt + left Control on a layout that produces characters with Ctrl+Alt | `keys.rs::modifiers`: all layout and key cases pass |
| 2 | Physical key, key location, base key (G2, G9): no scan code or extended flag in GPUI's events | the keystroke is a name; the scan code only computes it (`events.rs:1623-1643`, `keyboard.rs:148-160`) | **Patch**: `gpui_windows::current_key_message()` (virtual key, scan code, extended flag, recorded in `handle_key_event`; 40 lines) | `vendor/`: equal to the hook's record for 30/30 key-downs; keypad, Enter/keypad Enter, F13–F24 correct |
| 3 | Pause, Scroll Lock, Num Lock produce no event (G4; Ctrl+Break, Print Screen, Clear by the same code) | `parse_immutable` returns `None` (`events.rs:1572-1621`) | **Patch**: six key names | `vendor/`: delivered |
| 4 | No reconversion | `WM_IME_REQUEST` falls to `DefWindowProc` (`events.rs:81-170`); `text_for_range` is never called on Windows (`Z/gpui/src/platform.rs:2091-2107`) | **Patch**: answer `IMR_RECONVERTSTRING`, `IMR_CONFIRMRECONVERTSTRING` from the input handler, and `IMR_QUERYCHARPOSITION` (per-character candidate position) (90 lines) | `vendor/`: reconversion works, as in Notepad |
| 5 | Key-ups of keys the IME consumed reach the app (Japanese 7, Korean 3, Chinese 0) | `handle_keyup_msg` (`events.rs:453-468`) cannot know that the key-down was `VK_PROCESSKEY` | **Console**: send a release only for a press that was sent | `app.rs`: dropped, every press released once |
| 6 | Dead keys not flagged (G8) | `prefer_character_input` covers dead keys and AltGr alike (`events.rs:1645-1719`) | **Console**: a key left to the text path whose text never arrives is a dead key | `app.rs`: `^`, `´`, `¨` reported with empty text |
| 7 | Emoji panel (Win+.) does not open over a GPUI window | The panel finds the text caret through the Win32 system caret or the UI Automation focus; GPUI creates no system caret (no `CreateCaret` in `gpui_windows`) and builds its AccessKit tree only after a UIA client asks | **Console**: keep a hidden Win32 system caret at the focused text area's caret (`CreateCaret`/`SetCaretPos` on the window's thread, from the caret bounds Console already computes; 25 lines). It also serves tools that follow the system caret, such as Magnifier | `keys.rs::place_system_caret` (`--system-caret on`): panel at the caret, 😊 inserted |

Not gaps: composition shown and committed through IMM32 for the three IMEs in both areas;
candidate windows at the caret (GPUI's `ImmSetCompositionWindow`/`ImmSetCandidateWindow` with
`bounds_for_range`); Escape as in Notepad; the commit-then-Enter order of the Korean IME; F13–F24;
the UIA Edit with Value and Text patterns, selection and caret; polite live regions through
AccessKit (`accesskit_windows-0.34.0/src/adapter.rs:257-264`, `315-325`) with Console's rate
limit.

**Hook or patch for the key message (gap 2).** Both deliver the same data. Use the patch: it is
the route §8.1 names, it is needed anyway for gaps 3 and 4, and the hook is
`SetWindowsHookExW`, a keylogger-shaped call that security software may score even though it is
thread-local (§12.3, COMMON). The hook stays only in the spike, as the patch's cross-check.

## IMM32 versus TSF

`gpui_windows` uses IMM32 only (`events.rs:152-153`, `658-773`): `WM_IME_STARTCOMPOSITION`
places the composition and candidate windows at the caret, `WM_IME_COMPOSITION` delivers result
and composition strings to the input handler. There is no TSF code (no `ITfThreadMgr`, no text
store). The Microsoft IMEs are TSF text services; an IMM32 window reaches them through Windows'
compatibility layer, as Notepad's edit control does.

What users get through IMM32 (measured above): composition inline at the caret, candidate and
prediction lists at the caret, commit and cancel exactly as in Notepad, reconversion (with the
patch), the voice-typing panel, and the emoji panel once the app keeps a system caret (gap 7).
What TSF would add: the IME reading surrounding text
(document-aware conversion), input scopes, richer touch-keyboard and handwriting integration;
none of these is a case the spec lists, and reconversion and per-character positions are
reachable through IMM32 (gap 4).

**Estimate of a TSF patch to `gpui_windows`:** a COM text store (`ITextStoreACP2` with its lock
protocol, `ITfContextOwnerCompositionSink`, display attributes) over GPUI's `InputHandler`,
thread- and document-manager lifetime per window, focus association, and routing every key
through `ITfKeystrokeMgr` before GPUI's own `translate_accelerator`
(`Z/gpui_windows/src/platform.rs:605-610`, `1205-1212`), which changes the core of GPUI's key
dispatch. Comparable code: Chromium's TSF text store and bridge (about 2,000 lines), Firefox's
(about 7,000). For GPUI about 1,500–2,500 lines of Rust and 3–5 weeks with testing; not a
minimal patch and hard to carry across GPUI upgrades. **IMM32 meets every user-visible case run
here, so the spec's "TSF on Windows" (§8.4) is a question for the human, not a patch.**

## Patch mechanism

* `vendor/gpui_windows/`: upstream's crate at the pinned rev. Its manifest has Zed's workspace
  inheritance resolved (Zed's in-repository crates point at the same git rev, so everything
  unifies). `vendor/patches/gpui_windows.diff` is the whole difference to upstream: the code part
  is `src/events.rs` +128 lines and `src/gpui_windows.rs` +1 (gaps 2, 3, 4); the rest is the
  manifest. `vendor/rustfmt.toml` turns formatting off there, so the diff stays minimal;
  `cargo fmt --all` does not touch `vendor/`.
* Root `Cargo.toml`: `exclude = ["vendor"]` and
  `[patch."https://github.com/zed-industries/zed"] gpui_windows = { path = "vendor/gpui_windows" }`.
  The pinned rev is unchanged; the lockfile change is `gpui_windows` losing its git source.
* Build cost (Windows m6i.2xlarge, warm builder and sccache,
  `build -p console-ui --example text_input`): 196 s unpatched, 206 s patched; `gpui_windows`
  is compiled from source on every clean build (sccache does not cache path crates). No warnings
  from the vendored crate. 613 KB on disk. Linux and macOS: not built (Windows-only crate).
* Upgrading GPUI: copy the new rev's `crates/gpui_windows`, re-apply the diff, re-resolve the
  manifest, run this spike. Offering upstream: the diff is three independent hunks.
* For ADR-016 (contract change accepted 2026-11-18): `console-ui` Windows dev-dependencies
  `png 0.18`, `windows-core 0.62`, and `gpui_windows` at the pinned rev; root
  `exclude = ["vendor"]` and the `[patch]`. M1 needs `gpui_windows` as a normal Windows
  dependency of `console-ui` for `current_key_message()`.

## Linux and macOS (M3, M4)

What is Windows-specific in each fix (from the pinned source; nothing was run there):

* **Key details.** Windows: `GetKeyState` plus the patched key message. **macOS**: GPUI drops
  `keyCode` and the device-dependent modifier bits (`Z/gpui_macos/src/events.rs:94-109`);
  `[NSApp currentEvent]` inside the key handler is the `NSEvent` being dispatched and has both,
  so the Console-side route works, or a one-file `gpui_macos` patch. Option-as-Meta per side
  (§8.4) needs these bits. **Linux**: no such route; `gpui_linux` has the xkb keycode (evdev =
  keycode − 8, then the HID table) and the modifier keysyms (`Shift_L`/`Shift_R`,
  `ISO_Level3_Shift`) in `x11/client.rs` and `wayland/client.rs` but exposes neither: a
  `gpui_linux` patch of the same shape; `KP_` keysyms are stripped (salvage G3).
* **Keys GPUI drops.** Windows-only table; Linux and macOS name them already, except the keypad.
* **Input methods.** macOS: `NSTextInputClient` in `gpui_macos`, `unmarkText` commits. Linux:
  Wayland `text-input-v3` and X11 XIM in `gpui_linux`. The app's input-handler code (editor,
  live cell, dropping releases without a press) is platform-neutral. Reconversion and the emoji
  findings are Windows-only.
* **Accessibility.** Tree, text field, and live region are AccessKit nodes from platform-neutral
  code; `accesskit_macos` and `accesskit_unix` map `Live::Polite`. The UIA checks are
  Windows-only; M3/M4 need AT-SPI and NSAccessibility probes for the same assertions.

## Proposed decision

**Keep GPUI (D-10)** at the pinned revision, with a minimal patch to `gpui_windows` carried in
`vendor/` through a root `[patch]` (gaps 2–4, 129 code lines, +10 s per clean Windows build),
offered upstream. The rest of the input requirements are met by Console code around GPUI:
modifier sides and AltGr from `GetKeyState`, releases only after presses, dead keys from the text
path, a hidden Win32 system caret at the text caret (emoji panel), a polite rate-limited live
region through AccessKit. Accept IMM32 for the three IMEs: every case run behaves as in Notepad.
Whether §8.4 should say "the platform's input method framework" instead of "TSF" is for the human
to decide; a TSF patch (3–5 weeks) is not justified by any measured case.

**For M1 (the input editor and live cells):** take the live cell's event rules from
`app.rs` (one source of text; a key left to the text path is sent when its text arrives; IME
commit as one text; no release without a press), `keys.rs` minus the hook (use
`current_key_message()`), and the system caret; drop `crates/console-ui/src/input/` where it
encodes bytes (§5.5).

---

## Linux (M3-03, 2026-11-22)

Spec §19.2: spikes repeat when a platform enters its phase. **Run on EC2 Linux desktop
builders** (Ubuntu 24.04, arm64 Graviton c6g.4xlarge, the farm's Xvfb display `:99` 1920×1080,
Mesa lavapipe through Vulkan, a D-Bus session with AT-SPI on; `runner`, a standard user, bash
as login shell). Nothing ran on the local PC. Unlike the Windows spike, the cases run in the
**real window** (`console`, its daemon and session hosts), not a spike app: the editor is the
input editor, the "live cell" a real one running `read -r line; echo …` in bash, so what the
program read is the cell's output.

Driver: `apps/console/tests/linux/spike.rs` (test `the_text_input_on_a_desktop` in
`apps/console/tests/scenarios.rs`), on the Linux desktop driver (`tests/linux`): AT-SPI read
over zbus (`Cache.GetItems`, `AccessibleId`, the Text, Component and Action interfaces),
XTEST through `xdotool` (`key`, `keydown`/`keyup` for chords held as a person holds them),
layouts with `setxkbmap`, the X selections read and owned with x11rb as another application
would, IBus 1.5 with Mozc started by the test (`ibus-daemon --xim`, the window started with
`XMODIFIERS=@im=ibus`).

```
xtask remote run --os linux-arm64 --desktop --direct-nextest --prepare "build -p consoled -p console-host" -- \
    nextest run --config-file apps/console/tests/scenarios.nextest.toml -p console --run-ignored only --no-capture the_text_input
```

### Runs

| Run | Commit | Cases |
|---|---|---|
<<<<<<< HEAD
| 20261122-143228-46a0 | 3e4c99d | all; 6 failed: dead keys in the live cell (a stray character, gap L3), and the Japanese case: IBus was not reached (the window started before IBus's XIM server was registered, and GPUI looks for it once, at start). The next run waits for the XIM server, starts the window for this case only, and sets Mozc's `active_on_launch` (Mozc otherwise starts in direct input) |
| 20261122-150506-ed6e | 44b3f87 | all, **35/35 checks pass** (one KNOWN: no live region) |
| 20261122-183623-b16a | 1b813d8 | review round, `gpui_linux` patch applied: all pass but Right Ctrl, which `xdotool` sent together with Control_L (it presses a modifier's first key for any key of that modifier) |
| 20261122-190336-fe27 | bc3efa6 | review round, the keys of `modifier-sides` pressed by key code through XTEST: **41/41 checks pass** (one KNOWN: no live region) |
=======
| 20261122-143228-46a0 | 3e4c99d | all; 6 failed: dead keys in the live cell (a stray character, gap L3), and the Japanese case: IBus was not reached (the window started before IBus's XIM server was registered, and GPUI looks for it once, at start). The next run waits for the XIM server, starts the window for this case only, and sets Mozc's `active_on_launch` (Mozc otherwise starts in direct input) |
| 20261122-150506-ed6e | 44b3f87 | all, **35/35 checks pass** (one KNOWN: no live region) |
| 20261122-183623-b16a | 1b813d8 | review round, `gpui_linux` patch applied: all pass but Right Ctrl, which `xdotool` sent together with Control_L (it presses a modifier's first key for any key of that modifier) |
| 20261122-190336-fe27 | bc3efa6 | review round, the keys of `modifier-sides` pressed by key code through XTEST: **41/41 checks pass** (one KNOWN: no live region) |
| 20261122-220201-0aed | ef932c6 | fix check: with `compose` and AltGr released as `Multi_key`: **44/44 checks pass** (one KNOWN) |
>>>>>>> worktree-agent-a382988bec6794807

Evidence of each run: `target/remote/<run>/` (job log with the `CHECK` lines, the window's and
IBus's logs in it, `criterion/m3-03-i/results.json`, screenshots `screenshots/i-*.png`).

### Results

| Case | Result | What happened |
|---|---|---|
| `a11y-editor` | PASS | The input editor is AT-SPI role 79 (entry) named "Input editor", Focused and Editable, with the Text interface: text "hello world", caret 11 after End, selection 6..11 after Ctrl+Shift+Left. |
| `dead-altgr-de` (editor, live) | PASS (live after a fix) | `^` then `e` → ê, `´` then `a` → á, AltGr+Q → @, AltGr+E → € (AltGr held as `ISO_Level3_Shift` with the key, as a person presses it). The program read `êá@€`. First run: it read `'êá@€`: see gap L3. |
| `altgr-pl` (editor, live) | PASS | AltGr+A → ą, AltGr+L → ł, Shift+AltGr+A → Ą; the program read `ąłĄ`. |
| `dead-altgr-sv` (editor, live) | PASS (live after a fix) | `¨` then `u` → ü, AltGr+2 → @; the program read `ü@` (first run `[ü@`, gap L3). |
| `ime-ja` (editor, live) | PASS | IBus 1.5 with Mozc through XIM (GPUI's on-the-spot preedit): typing `nihon` shows the composition `にほｎ` in the editor, not committed (shot `i-ime-ja-composing`); Space converts, Enter commits 日本 once; in a live cell the program read `日本` once. The candidate list is Mozc's own window (IBus's panel is off on the builder); its position was not measured. |
| `compose` (editor, live) | PASS (fix check) | The Compose key, then `'`, then `e` → é; the program read `é`, nothing before it. GPUI marks an empty composition for the Compose key and each key inside the sequence and dispatches them without a character; the live cell keeps them back as it keeps a dead key. |
| `modifiers` | PASS | Right Ctrl+C interrupts a program in the live cell as Left Ctrl+C does; Right and Left Shift both type capitals. |
| `modifier-sides` | PASS | With the `gpui_linux` patch (review round): a program in the live cell asks for win32-input-mode, whose records carry the scan code and the modifier keys by side. Right Ctrl+A arrives as `65;30;1;1;4;1` (right Control), Left Ctrl+A as `65;30;1;1;8;1`; AltGr+Q on the German layout as `@` on the Q key (`81;16;64;1;9;1`), between Left Ctrl and Right Alt records, as Windows sends AltGr. AltGr released after Shift where it then reads `Multi_key` (`lv3:ralt_switch_multikey`) leaves nothing held: a plain A after it is `65;30;97;1;0;1`. |
| `clipboard` | PASS | Ctrl+C in the editor puts the selection on CLIPBOARD (read by another X client through x11rb); Ctrl+V pastes another client's CLIPBOARD; Ctrl+Shift+V in a live cell pastes it into the program. OSC 52 writes reach CLIPBOARD only after the question (workbench C and C2, same run: allowed once, then without asking). |
| `primary` | PASS (after a fix) | A selection in the editor becomes PRIMARY for other clients; a middle click pastes another client's PRIMARY in the editor and, in a live cell, into the program (gap L4). |
| `a11y-announce` | KNOWN | No AT-SPI `Announcement` while a live cell printed six lines: the window has no live region (all platforms; see gap L5). |

Not run: Wayland input methods (text-input-v3 on sway), IBus's panel and candidate positions,
Orca speech (manual), a keyboard with physical side keys beyond XTEST's.

### Gaps

| # | Gap (evidence) | Cause (pinned source) | Fix | State |
|---|---|---|---|---|
| L1 | Modifier sides, AltGr as a state, the physical key are not reported on Linux (`modifiers`; `keys/native.rs` sent every modifier as its left side, no AltGr, no physical key) | GPUI's `Modifiers` are booleans from the X11 state / XKB mask; modifier keys never reach a window (`Z/gpui_linux/src/linux/x11/client.rs` `KeyPress`: `if keysym.is_modifier_key() { return }`; `wayland/client.rs` `wl_keyboard::Event::Key` guards); the key code only names the keystroke | **Patch** (`vendor/patches/gpui_linux.diff`, below): `current_key_message()` with the evdev code and the modifier keys held by side; Console reads it in `keys/native.rs` | **Applied** after review (`vendor/gpui_linux`); case `modifier-sides` |
| L2 | `KP_` keys are named by their digit (`keystroke_from_xkb` strips `kp_`), so the keypad is not told from the main row | `Z/gpui_linux/src/linux/platform.rs` `keystroke_from_xkb` | With L1's evdev code: the location decides (as `hid::keypad_key` on Windows) | Open: the evdev code is there since L1 |
| L3 | A dead key in a live cell reached the program as a stray character before the composed one (`'êá@€`, `[ü@`) | GPUI's Linux compose marks the accent (`handle_ime_preedit`) and then dispatches the dead key as a key-down without a character (`x11/client.rs` `Status::Composing`), which the capture sent as a key | **Console** (`keys/mod.rs`, Linux only): a character key-down without a character and without Control, Alt or Super while a composition is open (also an empty one: the Compose key's) sends nothing (the capture's rule 2) and leaves *Send the next key* waiting; any other key ends the compose and reaches the program | Fixed, tests `a_dead_key_composed_as_marked_text_sends_nothing`, `a_compose_sequence_sends_only_its_character`, `keys_that_end_a_compose_reach_the_program` |
| L4 | No PRIMARY selection (spec §8.4 "on Linux both CLIPBOARD and PRIMARY, middle-click paste") | Console never called GPUI's `write_to_primary`/`read_from_primary` | **Console** (`editor/mod.rs`, `keys/mod.rs`): the editor's selection becomes PRIMARY; a middle click pastes it in the editor and into a live cell | Fixed, test `a_selection_becomes_primary_and_a_middle_click_pastes_it` |
| L5 | No polite announcement of a live cell's output (spec §8.5) | The window has no live region (no `Live::Polite` node anywhere in `console-ui`; M2-05 noted it) | **Console**, all platforms: a rate-limited polite region per live cell (the spike's `app.rs` has one); AccessKit maps it to AT-SPI `Object:Announcement` (`accesskit_atspi_common` `adapter.rs:72-77`) | Open (not Linux-specific) |
| L6 | Output and live screens were invisible to AT-SPI (Orca): a `Terminal` node's value is not exposed | AccessKit gives a node AT-SPI's Text interface only with `TextRun` children (`accesskit_consumer` `text.rs:1402`) | **Console** (`terminal/element.rs`): each region carries its text as text runs, one per line | Fixed, test `the_text_runs_are_the_lines_of_the_region_text`; every output check of the Linux driver reads through it |
| L7 | The focused live cell has no accessible node: Orca hears the whole window when a program takes the keyboard (GUI log: "focused element … has no accessibility node") | `keys/mod.rs` `LiveInput::element` gives its `div` an id and no role | **Console**, all platforms: a role and a name for the capture | Open |

Not gaps: dead keys and AltGr in the editor and in live cells on de, pl and sv (xkb compose in
GPUI); IBus composition through XIM, inline at the caret, committed once; CLIPBOARD both ways;
the editor as an editable text with caret and selection; OSC 52 through the question only.

### The `gpui_linux` patch (applied, review round)

`vendor/patches/gpui_linux.diff`, applied as `vendor/gpui_linux/` the way `gpui_windows` is
(ADR-110: upstream's crate at the pinned revision, the manifest's workspace inheritance resolved,
LICENSE-APACHE copied, a root `[patch]` entry; the lockfile changes in two lines). `gpui_linux`
gains `current_key_message()` → `KeyMessage { evdev, key_up, held }` while a window handles a
key-down or key-up the display server delivered: the evdev code of the physical key (XKB key
code − 8) and the modifier keys held, by side (`HELD_SHIFT_LEFT` … `HELD_ALT_GRAPH`).

* **Held keys by key code.** A modifier key's bit is recorded under its key code at the press;
  every key release clears its key code's entry, whatever its symbol is by then (released with
  Shift down, AltGr can read `Multi_key`, which is no modifier; `shift:both_capslock`).
  `Mode_switch` counts as AltGr. Unit tests in `key_message.rs`.
* **Reset when the keyboard moves.** X11 `FocusIn` and Wayland `enter` reset the set; `enter`
  seeds it from the keys the compositor reports down; `FocusOut` and `leave` clear it before the
  window lookup. A modifier pressed before an X11 window had the keyboard is not in the set:
  Console reconciles with GPUI's `Modifiers`, which come from the server's state (a modifier
  down without a key seen is the left one; a key seen whose modifier is not down is dropped).
* **Documented limits.** `evdev = key code − 8` holds on Wayland and on X servers with evdev
  key codes (X.Org with libinput or evdev, Xvfb). A keystroke GPUI replays later has no
  message; one it replays while dispatching a later key sees that key's message (latent:
  Console has no multi-key bindings in a live cell).

Console's side (`keys/native.rs`, `keys/hid.rs`): sides and AltGr from `held`, the physical key
from `evdev` through an evdev → HID table, the press id from the evdev code. Keypad keys by
location (gap L2) are not done: GPUI's key name still drops `KP_`.

### Proposed decision (Linux)

**Keep GPUI on Linux too.** XKB compose, XIM and AccessKit's AT-SPI adapter carry every text
input and accessibility case of the spike; what failed was Console's (fixed: L3, L4, L6, and the
terminal font below) or is Console's to add on every platform (L5, L7). One `gpui_linux` patch is
needed for modifier sides, AltGr and the physical key (L1): the shape of ADR-110, carried the
same way (`vendor/gpui_linux`, applied after review). Keypad keys by location (L2) can follow on
the same evdev code.

Found in the same runs, outside Spike I's list: GPUI's Linux text system resolves fonts by family
name only, so the fontconfig alias `monospace` named no font and terminal text was set in a
proportional fallback; `terminal/metrics.rs` now names the distributions' monospaced families
(resolving the alias through fontconfig would take unsafe FFI to `yeslogic-fontconfig-sys`, in
the Linux graph through `font-kit`, with its link mode undecided: not done).
