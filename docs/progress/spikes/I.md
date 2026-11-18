# Spike I — text input and accessibility on the pinned GPUI (spec §19.2, D-10)

Date: 2026-11-18 · WP M0-22 · Spec: §3.3, §3.5, §5.5, §8.1, §8.3–§8.5, §15.1, §19.1 D-10,
§19.2 Spike I. GPUI: Zed v1.28.1, `e8bc16ac` (ADR-016). `Z` below is
`~/.cargo/git/checkouts/zed-a70e2ad075855582/e8bc16a/crates` (Apache-2.0 crates only).

**Status: PARTIAL. Built and linted on EC2 (Windows, Linux arm64); no case has run yet.** The
cases need the EC2 desktop mode (`remote run --desktop`, WP M0-17), not yet merged. Every
"pending" below is unverified; nothing was run on the local PC.

## What was built

| Part | Where | What it is |
|---|---|---|
| Spike app | `crates/console-ui/examples/text_input.rs`, `text_input/app.rs` | One window. **Input editor**: GPUI's input-handler path (`EntityInputHandler`: marked text drawn underlined, `bounds_for_range` for the candidate window, `invalidate_character_coordinates` on every composition change), AccessKit `TextInput` with a `TextRun` child and the selection. **Live cell**: every key becomes a C-2.0 `KeyEvent` (`console_domain::input::KeyEvent`: key, action, modifier sides, AltGr, Caps/Num Lock, physical HID usage, text); text that arrives without a key (an IME commit) is one `InputEvent::Text`. **Live region**: a polite AccessKit `Label`, at most one announcement per second, output in between coalesced. `--log` writes every GPUI key event (with the native key message), every input-handler call, every editor state, every event the live cell would send, every announcement. |
| Key details outside GPUI | `text_input/keys.rs` | A `WH_GETMESSAGE` hook **for the GPUI thread only** records the key message GPUI is about to dispatch (virtual key, scan code, extended flag); `GetKeyState` of the sided virtual keys gives the sides, AltGr (right Alt + injected left Control on layouts that have AltGr), Num/Caps Lock. Scan code → USB HID table. |
| Driver | `text_input/driver.rs`, `screen.rs`, `uia.rs` | Runs in the EC2 desktop session as `console-runner`. Per case: starts the app, brings it to the foreground, switches the app's thread to the layout or IME (`WM_INPUTLANGCHANGEREQUEST`, then `WM_IME_CONTROL` for open status and conversion mode), types with `SendInput` scan codes, screenshots the desktop (PNG) while composing, lists windows that appeared (candidate windows), and reads UI Automation from its own process (tree dump, Value and Text patterns, `LiveRegionChanged` events with cached name and live setting). Prints `CASE` lines; writes `results.json`, the app logs, screenshots. Refuses to run unless the user is `console-runner`. |
| Patch prototype | `vendor/gpui_windows/`, `vendor/patches/gpui_windows.diff` | See "Patch mechanism". |

How to run (EC2 desktop builder only):

```
xtask remote run --os windows --gpui --desktop --wp M0-22 -- run -p console-ui --example text_input -- drive --out target/spike-i [--only <case prefix>,...]
```

## Results

Cases (22, in `driver.rs::cases`), all **pending** the desktop run:

| Case | Area | Checks |
|---|---|---|
| `a11y-editor` | editor | UIA Edit, name, focus, Value "hello world", Text pattern document, selection 6..11 "world", caret 11 after End; live-region node Polite; tree dump |
| `a11y-live-region` | live | ≥1 `LiveRegionChanged`, no more than the app's announcements, gaps ≥ 0.95 s, Polite, last one ends with the last output |
| `keys-us-live` | live | left/right Shift, Ctrl, Alt, Win (with F13); Enter vs keypad Enter (HID 0x28/0x58); keypad 1 with Num Lock on/off; keypad +; F13–F24; Pause/Scroll Lock/Num Lock delivered or not; every press released once; patched key message equals the hook's (patched build) |
| `dead-altgr-de`, `altgr-pl`, `dead-altgr-sv` | live, editor | `^e`→ê, `´a`→á, AltGr+Q→@, AltGr+E→€, real LCtrl+LAlt+Q not AltGr; AltGr+A→ą, AltGr+L→ł, Shift+AltGr+A→Ą; `¨u`→ü, AltGr+2→@ |
| `ime-ja`, `ime-zh`, `ime-ko` (+ `-escape`) | live, editor | marked text shown, conversion, committed text exact and once, no GPUI key-down or live-cell key event during composition, Escape clears without commit, candidate window near the caret (screenshots + window list) |
| `ime-ja-reconvert-editor`, `emoji-panel-editor`, `voice-typing-editor` | editor | reconversion of a selection; Win+. inserts an emoji; Win+H (no microphone on EC2: recorded only) |

Gates run so far (EC2):

* Windows: `clippy -p console-ui --all-targets -- -D warnings` passes at 565ad3d (m6i.2xlarge).
* Linux arm64: `clippy -p console-ui --example text_input --lib -- -D warnings` passes at 565ad3d
  and with the patch at e37c8b9. `--all-targets` fails on main's
  `crates/console-ui/tests/blocks_demo.rs:44` (`WINDOW_TITLE` unused on Linux), not this WP's file.

## Gaps

Source references are to the pinned revision (`Z/…`). "Console" means code in `console-ui`'s
Windows key path (allowed: §13.1 rule 3 permits `cfg(windows)` in the GPUI crates).

From the source; runtime confirmation pending:

| Gap | Cause (pinned source) | Fix | Prototype |
|---|---|---|---|
| Modifier side, AltGr, Num Lock (G1, G6, G7) | `Modifiers` has five booleans; `current_modifiers` reads `VK_CONTROL`/`VK_MENU`/`VK_SHIFT` only (`Z/gpui_windows/src/events.rs:1783-1797`) | Console: `GetKeyState` of the sided keys in the key handler; AltGr = right Alt + injected left Control on a layout with AltGr | `keys.rs::modifiers` (no patch) |
| Scan code, extended flag, key location, base key (G2, G9) | the keystroke is a name; scan code used only to compute it (`events.rs:1623-1643`, `keyboard.rs:148-160`) | patch: `gpui_windows::current_key_message()` (≈40 lines); or a thread-only `WH_GETMESSAGE` hook in Console | both built: hook in `keys.rs`, patch in `vendor/` |
| Pause, Ctrl+Break, Scroll Lock, Num Lock, Print Screen, Clear produce no event (G4) | `parse_immutable` returns `None` (`events.rs:1572-1621`) | patch: six names | `vendor/` |
| Reconversion, per-character IME positions | `WM_IME_REQUEST` not handled; `text_for_range` unused on Windows | patch: `IMR_RECONVERTSTRING`, `IMR_CONFIRMRECONVERTSTRING`, `IMR_QUERYCHARPOSITION` (≈90 lines) | `vendor/`, built, not run |
| Key-ups of keys an IME consumed reach the app (expected) | `handle_keyup_msg` (`events.rs:453-468`) does not know the press was `VK_PROCESSKEY` | Console: send a release only for a press it sent | `app.rs` (orphan releases dropped and logged) |
| Live region | none expected: AccessKit raises `LiveRegionChanged` for a named node with `Live::Polite` (`accesskit_windows-0.34.0/src/adapter.rs:257-264`, `315-325`); a custom element sets it | Console: polite label node + rate limit | `app.rs` |

## IMM32 versus TSF

`gpui_windows` uses IMM32 only (`Z/gpui_windows/src/events.rs:152-153`, `658-773`): it handles
`WM_IME_STARTCOMPOSITION` (places the composition and candidate windows at the caret,
`ImmSetCompositionWindow`/`ImmSetCandidateWindow`) and `WM_IME_COMPOSITION` (result string →
`replace_text_in_range`, composition string → `replace_and_mark_text_in_range`); it does not
handle `WM_IME_REQUEST`, `WM_IME_ENDCOMPOSITION`, `WM_IME_SETCONTEXT`, or `WM_IME_NOTIFY`, and
it has no TSF code (`ITfThreadMgr`, a text store) at all. The Microsoft IMEs are TSF text
services; an IMM32 window gets them through Windows' compatibility layer (CUAS).

What TSF would add over IMM32 for Console: reconversion and document-aware conversion (the text
store gives the IME the surrounding text), precise per-character rectangles for the IME
(`GetTextExt`), touch-keyboard and handwriting integration, and the input scope. Several of
these are also reachable through IMM32 (`WM_IME_REQUEST` with `IMR_RECONVERTSTRING`,
`IMR_QUERYCHARPOSITION`, `IMR_DOCUMENTFEED`), which GPUI does not answer.

**Estimate of a TSF patch to `gpui_windows`:** a COM text store (`ITextStoreACP2` with its
lock protocol, `ITfContextOwnerCompositionSink`, display attributes) over GPUI's
`InputHandler`, thread-manager and document-manager lifetime per window, focus association,
and routing every key through `ITfKeystrokeMgr` *before* GPUI's own `translate_accelerator`
(`Z/gpui_windows/src/platform.rs:605-610`, `1205-1212`), which changes the core of GPUI's key
dispatch. Comparable implementations are 1,300–2,000 lines (Chromium's TSF text store and
bridge) up to ~7,000 (Firefox). For GPUI: about 1,500–2,500 lines of Rust, 3–5 weeks with
testing against the three IMEs, the emoji panel, the touch keyboard, and voice typing. It is not
a "minimal patch" (§8.1) and would be hard to carry across GPUI upgrades.

## Patch mechanism

Built and measured (commit e37c8b9, temporarily reverted in 0893d18 so that the first desktop
run measures GPUI as pinned; restore with `git revert 0893d18`):

* `vendor/gpui_windows/`: upstream's crate at the pinned rev; its manifest has Zed's workspace
  inheritance resolved (in-repo Zed crates point at the same git rev). `vendor/patches/
  gpui_windows.diff` is the full difference to upstream. `vendor/rustfmt.toml` disables
  formatting so the diff stays minimal.
* Root `Cargo.toml`: `exclude = ["vendor"]` and
  `[patch."https://github.com/zed-industries/zed"] gpui_windows = { path = "vendor/gpui_windows" }`.
  The rev is unchanged. Lockfile change: `gpui_windows` loses its git source, nothing else.
* Build cost (Windows EC2 m6i.2xlarge, warm builder, `build -p console-ui --example text_input`):
  196 s unpatched, 206 s patched (`gpui_windows` is a path crate, which sccache does not cache).
  No warnings from the vendored crate. Disk: 613 KB. Linux: unaffected (Windows-only crate).
* Upgrading GPUI: copy the new rev's crate, re-apply the diff, rebuild; the diff touches three
  files.

## Linux and macOS (M3, M4)

What is Windows-specific in each fix, and what the other backends need (read from the pinned
source; nothing was run there):

* **Key details (sides, physical key, AltGr, Num Lock).** Windows: the thread's key message
  plus `GetKeyState` (prototype above), or the `gpui_windows` patch. **macOS**: GPUI drops
  `keyCode` and the device-dependent modifier bits (`Z/gpui_macos/src/events.rs:94-109`), but
  `[NSApp currentEvent]` inside the key handler is the `NSEvent` being dispatched, with both:
  the same "outside GPUI" route works, or a one-file patch to `gpui_macos`. Option-as-Meta per
  side (§8.4) needs exactly these bits. **Linux**: no such route; `gpui_linux` has the xkb
  keycode (evdev = keycode − 8, then the HID table) and the keysym of each modifier press
  (`Shift_L`/`Shift_R`, `ISO_Level3_Shift` for AltGr) in `x11/client.rs` and
  `wayland/client.rs`, but exposes neither: a `gpui_linux` patch of the same shape as the
  Windows one (a "current key message" accessor) is needed, and `KP_` keysyms are stripped
  (salvage G3).
* **Keys GPUI drops (G4).** Windows-only table (`parse_immutable`). Linux and macOS name these
  keys through keysyms/`keyCode` already, except the keypad (G3).
* **Input methods.** Windows: IMM32 (below). macOS: `NSTextInputClient` is implemented in
  `gpui_macos` (marked text, `firstRectForCharacterRange`); `unmarkText` commits. Linux:
  `gpui_linux` talks Wayland `text-input-v3` and X11 XIM itself; IBus/Fcitx work through those,
  not through their own D-Bus APIs. The input-handler code of the app (editor and live cell)
  is platform-neutral and carries over unchanged.
* **Accessibility.** The tree, the text field, and the live region are AccessKit nodes built
  by platform-neutral code; `accesskit_macos` and `accesskit_unix` (AT-SPI) map `Live::Polite`
  to their announcement mechanisms. The UI Automation checks of the driver are Windows-only;
  M3/M4 need an AT-SPI and an NSAccessibility probe for the same assertions.

## Proposed decision

**Pending the desktop run.** If the cases confirm the source reading: keep GPUI (D-10) with the
small `gpui_windows` patch carried through `vendor/` + `[patch]`, and accept IMM32 (through
Windows' TSF compatibility layer) for the three IMEs; whether the spec's "TSF" wording should
then change is a question for the human, not a patch.
