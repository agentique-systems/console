# M1-14 — GUI input: what GPUI reports, what it does not, and how to verify on hardware

Work package M1-14 (`console_ui::input`, spec §7.4, §5.7, §13.2 "Paste", §14.2). Read from the
pinned GPUI source on 2026-11-14. Nothing in this document was verified on a real keyboard:
no window was opened and no input was injected (COMMON.md, "The machine is in use by a
person"). Section 7 is the checklist for the human.

`Z` = `~/.cargo/git/checkouts/zed-a70e2ad075855582/e8bc16a/crates`. Only Apache-2.0 crates
were read: `gpui`, `gpui_windows`, `gpui_macos`, `gpui_linux` (licence fields checked). The GPL
crates `terminal` and `terminal_view` were not opened. No key table was copied from anywhere:
the key *names* below are GPUI's own strings, and every encoding is `console-input`'s.

## 1. What a key press looks like in GPUI

A key that types a character reaches the application twice:

1. `KeyDownEvent { keystroke: Keystroke { modifiers, key, key_char }, is_held,
   prefer_character_input }` (`Z/gpui/src/interactive.rs:24-35`,
   `Z/gpui/src/platform/keystroke.rs:18-33`), dispatched to key bindings first and then to key
   listeners (`Z/gpui/src/window.rs:6435-6459`).
2. If no listener stopped the event, the text, through the window's `InputHandler`
   (`replace_text_in_range`).

| Backend | After an unhandled key-down | Evidence |
|---|---|---|
| Windows | `TranslateMessage` runs; `WM_CHAR` → `replace_text_in_range`. Control characters are dropped. `WM_SYSCHAR` (Alt+key) and `WM_DEADCHAR` are not handled. | `Z/gpui_windows/src/platform.rs:1205-1212`, `events.rs:470-477`, `events.rs:1407-1436`, message list `events.rs:149-153` |
| macOS | The event goes to the input context → `insertText:` / `setMarkedText:`. While text is marked, or when the key has no `key_char`, the input context gets the event *before* GPUI's listeners. | `Z/gpui_macos/src/window.rs:2739-2840`, `3535-3581` |
| Linux | `replace_text_in_range(key_char)`, only when no modifier but Shift is held. Compose sequences are run by `gpui_linux` itself. | `Z/gpui_linux/src/linux/x11/window.rs:1196-1222`, `wayland/window.rs:1584-1607`, `wayland/client.rs:2186-2224` |
| Test platform | `Window::dispatch_keystroke`: `dispatch_input(key_char)` whatever the modifiers. | `Z/gpui/src/window.rs:5823-5846` |

In every backend a stopped key-down delivers no text. That gives the rule this package
implements (`crates/console-ui/src/input/mod.rs`, "One source of text"):

> A key-down is encoded on the key path exactly when its propagation is stopped. Text that
> arrives through the input handler is always sent.

`InputState::key_down` leaves a key to the text path when (a) a composition is active, (b) it
is a Windows dead key or the key after one, (c) the encoder's bytes for it would equal the
text the platform is about to deliver, or (d) its text was made by a character-producing
modifier (AltGr, a composing Option) under kitty report-all-keys without associated text. A
key the input method did not take (Escape, a command chord; `HostOs::ends_composition`) ends
a composition instead of being swallowed by it. `HostOs::delivers_text` is the model of the table above; a key the
backend delivers no text for is never left to the text path (the lost-key case: Alt+letter on
Windows, any modified key on Linux).

## 2. GPUI limitations

Each row: what is missing, where the source shows it, what the user sees, and a route.
"Upstream" means a change in `gpui*`; ADR-016 pins the revision, so that is a contract change
request, not something this package may do.

| # | Not reported by GPUI | Evidence | User-visible consequence | Proposed route |
|---|---|---|---|---|
| G1 | **Modifier side** (left/right Shift, Control, Alt, Super). `Modifiers` has five booleans. | `Z/gpui/src/platform/keystroke.rs:491-515`; Windows reads `VK_CONTROL`/`VK_MENU`/`VK_SHIFT` only, `Z/gpui_windows/src/events.rs:1783-1791`; macOS `Z/gpui_macos/src/events.rs:94-109`; Linux `Z/gpui_linux/src/linux/platform.rs:1645-1657` | macOS **Option-as-Meta per side** (spec §7.4) cannot be honoured: `AltSide::Unknown` matches every per-side setting, so `Left` and `Right` behave like `Both`. Kitty modifier-key reports always name the left key. | Upstream: add the side to `Modifiers` or `ModifiersChangedEvent` (macOS has the device-dependent flag bits; Windows `GetKeyState(VK_LMENU/VK_RMENU)`; xkb has the keysym). Until then expose only `None`/`Both` in settings on macOS. |
| G2 | **Key location and physical key**: no scan code, no virtual key, no keypad flag, no extended-key flag. A keystroke is a key *name*. | `keystroke.rs:18-33`; Windows uses the scan code only to compute the name, `events.rs:1623-1643`; keypad digits become `"0"`…`"9"` through `MapVirtualKeyW(VK_TO_CHAR)`, `Z/gpui_windows/src/keyboard.rs:162-172`; keypad Enter is `VK_RETURN` → `"enter"`, `events.rs:1577`; macOS `NUMPAD_ENTER_KEY` → `"enter"`, `Z/gpui_macos/src/events.rs:368-371` | **win32-input-mode cannot be produced** (`KeyEvent::win32` is always `None`; the encoder falls back to VT input, which M0-04 measured conhost accepts, but key-ups and exact modifier state for native console programs are lost). **Application keypad mode (DECKPAM) never applies** on Windows and macOS: keypad keys are sent as the main-block keys. | Upstream: carry `scan_code`, `virtual_key` and an `is_keypad`/`is_extended` flag in `Keystroke` (Windows has all three in `lparam`/`wparam` at `events.rs:1531`, `1631`). Alternative without upstream: a Windows-only low-level hook is **not** acceptable (it would see other applications' keys). |
| G3 | **Keypad on Linux, partly.** `gpui_linux` strips `KP_` from the keysym name. | `Z/gpui_linux/src/linux/platform.rs:1536-1538`, `1475-1476` | `KP_Add`, `KP_Subtract`, `KP_Multiply`, `KP_Divide`, `KP_Decimal`, `KP_Separator`, `KP_Equal`, `KP_Begin` are recognisable (their names exist only on the keypad) and are translated. Keypad digits, Enter, and cursor keys are not. | Same upstream change as G2. |
| G4 | **Keys without a character and outside GPUI's table produce no event on Windows**: Pause, Scroll Lock, Print Screen, Num Lock, keypad 5 without Num Lock (`VK_CLEAR`). | `events.rs:1566` (`parse_normal_key(...)?`), `1630-1633`, `keyboard.rs:162-166` | These keys never reach the terminal on Windows (kitty protocol codes 57359–57362 cannot be sent; `Ctrl+Break` cannot be sent). | Upstream: name these keys in `parse_immutable`. |
| G5 | **Modifier keys as keys.** A modifier press or release is a `ModifiersChangedEvent` with the new state; there is no key-down/key-up for it and no key identity. | `events.rs:1534-1548`; `Z/gpui/src/interactive.rs:60-67` | Under kitty report-all-keys the modifier-key reports are derived from the state change (always the left key; AltGr on Windows appears as left Control plus left Alt). Two modifiers changing in one event are reported in a fixed order. | With G1 fixed the side is known. |
| G6 | **Lock state**: Caps Lock is reported; Num Lock and Scroll Lock are not. The Caps Lock *key* is not an event. | `keystroke.rs:699-705`; `events.rs:1550-1564` | `Modifiers::num_lock` is always false (it only matters for the keypad, see G2). The kitty Caps Lock key code is never sent. | Upstream, together with G2. |
| G7 | **AltGr as a state.** Windows reports AltGr as Control+Alt. `prefer_character_input` says "the character depends on the held modifiers", nothing more. | `events.rs:1683-1718`, `1783-1787` | The Windows Terminal rule is used instead (R4): Control+Alt with a produced character above U+0020 other than U+007F is AltGr. A real Control+Alt+key on a layout that has an AltGr character on that key types the character; this is what Windows itself does, and `altgr_is_text = false` turns it off. The 50 ms left-Control/right-Alt timing rule of Windows Terminal cannot be applied (no side, no timestamps). | Upstream: report `VK_RMENU` with the injected `VK_LCONTROL`. |
| G8 | **Dead keys are not flagged.** Windows: same flag as G7 (`ToUnicode` < 0). macOS: the accent is folded into `key_char`. | `events.rs:1668-1675`; `Z/gpui_macos/src/events.rs:555-568` | Handled for the legacy modes on all platforms and for every mode on Windows when no Control/Alt/Win is held (`HostOs::is_dead_key`). **Not handled:** a dead key on the AltGr layer (Windows) or any dead key on macOS *while the application has set kitty report-all-keys or modifyOtherKeys 2 with Shift*: the dead key is then encoded as a key and the composition does not start. | Upstream: a `is_dead_key` flag on `KeyDownEvent`. |
| G9 | **Shifted digits and punctuation lose the base key and the Shift bit.** GPUI names the key by the shifted character. | Windows `keyboard.rs:148-160`; macOS `Z/gpui_macos/src/events.rs:469-480`; Linux `platform.rs:1565-1572` | Text and C0 bytes are right (`Ctrl+Shift+2` → NUL). Under the kitty protocol `Ctrl+Shift+2` is reported as `CSI 64;5u` (key `@`, Control) instead of `CSI 50;6u`; the shifted-key alternate is only known for letters. Applications that bind "Control+Shift+digit" by key code do not see it. | Upstream: keep the unshifted key and Shift in the keystroke (the Windows code already has both). |
| G10 | **Layouts without Latin letters report the US key as `key`.** | `keystroke.rs:22-27`; Linux `platform.rs:1557-1558` | Handled: when no Control/Alt/Super is held, the typed letter becomes the key and the US character the base-layout key (kitty model). With Control held only the US key is known, which is what shortcuts want. | None needed. |
| G11 | **Windows uses IMM32, not TSF.** No `WM_IME_ENDCOMPOSITION` handling. | `events.rs:152-153`, `658-773`, `1492-1520` | Spec §7.4 says "IME composition goes through TSF": not met. Composition works through the IMM compatibility layer; a cancelled composition is only visible as an empty composition string, which this package treats as cancel. Whether TSF-only input (Windows voice typing, handwriting panel, some third-party IMEs) reaches the window is **unverified** (checklist W-7). Reconversion and surrounding-text queries are impossible in a terminal anyway. | ADR: accept IMM32 for M1 and record the deviation from §7.4, or upstream TSF support. |
| G12 | **Wheel notches.** Windows multiplies the wheel delta by the system "lines per notch" setting and reports lines; Shift+wheel is turned into a horizontal scroll. | `events.rs:564-599`, `616-638` | One wheel report is sent per line, so one notch is three reports with the Windows default. Applications that scroll three lines per report scroll nine. Shift+wheel never reaches the application (Shift bypasses mouse reporting anyway). | Setting "lines per wheel report", or upstream: report the raw notch count. |
| G13 | **Test platform**: the registered input handler cannot be taken by a test outside `gpui`. | `Z/gpui/src/app/test_context.rs:661` (`pub(crate) fn test_window`); `Window::platform_window` is private | Marked-text calls are made on `TerminalInput::input_handler()`, which shares its state with the registered handler; commits *are* driven through the registered handler with `Window::dispatch_keystroke`. | None needed; upstream could make `test_window` public. |
| G14 | **Replayed keystrokes look like dead keys on Windows.** After a pending multi-key binding times out, GPUI replays the keys with `prefer_character_input: true`. | `Z/gpui/src/window.rs:6714-6750` | Only if the owner binds a multi-key sequence starting with a plain character: the replayed key and the next one take the text path. Each is still sent exactly once. | Fixed by G8. |
| G15 | **Presentation feedback for the preedit string**: none needed from GPUI; listed so it is not forgotten. | — | The preedit string is exposed (`TerminalInput::composition`) but drawn by the owner; until the grid draws it, composing is blind. The candidate window is placed at `set_cursor_cell`. | Next UI package. |
| G16 | **X11 and Wayland: a compose sequence that completes under Control is never ended.** The completing key is rewritten to the composed symbol; no commit, no unmark, and no text (Control is held). | X11: `Z/gpui_linux/src/linux/x11/client.rs:1163-1207` (`Composed` branch 1166-1171), `x11/window.rs:1208-1221`. Wayland: `wayland/client.rs:2200-2206`, `wayland/window.rs:1596-1606` | Dead key, then Control+letter where the letter composes (`´` then Control+C on a layout with `ć`): the chord is lost, because GPUI names the key `cacute`. Without the exit described in §3 the marked text would also stay for ever and swallow Enter and the arrow keys. | Upstream: reset the compose state when a non-Shift modifier is held, and send the original key. Here: the chord ends the composition (decision 8). |
| G17 | **Which buttons are held is not reported truthfully once two were held together.** Wayland keeps one pressed-button slot that any release clears; Windows releases the mouse capture on any button-up, and a move over the non-client area always names no button; X11 never names the side buttons. | `Z/gpui_linux/src/linux/wayland/client.rs:2585`, `2600`, `2514`; `Z/gpui_windows/src/events.rs:515`, `1046-1050`; `Z/gpui_linux/src/linux/x11/event.rs:56-66` | A release that never reaches the window (button released outside it) is found from the next move only while that button was the only one in play (decision 4). After two buttons were held together on Windows or Linux, a lost release leaves the button claimed, and moves are reported as its drag, until the button is pressed again or the terminal loses the focus. On Linux a side button's lost release is ended by the next click of another button; really holding a side button and clicking another one ends its claim early, and its real release then goes to the owner. | Upstream: report the set of held buttons in `MouseMoveEvent`, or deliver `MouseExited`/capture-loss with that set. |

Not gaps (checked, because the brief asked): **key-up is reported on all three backends** for
ordinary keys (`Z/gpui_windows/src/events.rs:411-422`, `453-468`; `Z/gpui_macos/src/events.rs:144-146`;
`Z/gpui_linux/src/linux/wayland/client.rs:2275-2286`, `x11/client.rs:1229`). Missing are only
the modifier keys (G5) and the keys of G4. Keys consumed by an input method produce neither
event, which is correct.

## 3. Decisions made in this package

1. **`unmark_text` depends on the host.** On macOS it commits: AppKit's contract for
   `unmarkText` is that the receiver accepts the marked text as if it had been inserted, so
   the preedit string is sent as committed text. On Linux it discards: `gpui_linux` calls it
   when an XIM composition is reset by a **mouse press** (`x11/client.rs:1243-1247`), where
   the user confirmed nothing. Windows never calls it (`Z/gpui/src/platform.rs:2137`). ADR
   input 6.
2. **Committed text is plain UTF-8 in every keyboard mode**, with C0, DEL and C1 removed. It
   is not a paste: no markers, no confirmation.
3. **STATUS F-14 (a character-producing modifier under kitty flag 8 without flag 16).**
   Reading: a program that sets report-all-keys without associated text derives text from
   the key code. For AltGr+Q the encoder's `CSI 113 u` therefore *types `q`*; the `@` is not
   merely missing, the wrong character appears. The produced text has to reach the program,
   and plain UTF-8 is the only channel that mode leaves for text without a key (it is also
   how input-method text arrives there). So `InputState::key_down` leaves such a key to the
   text path, and `@` is sent as plain text. With flag 16 the encoder's `CSI 113;;64u` is
   used. The same rule covers the other character-producing modifier, a composing Option on
   macOS (Option+S → `ß`, not `CSI 115 u`). See request C1 and ADR input 5.
4. **Mouse: a press and its release belong to the same side.** A press over a cell while a
   mouse mode is set and Shift is not held is the application's, and *claims* that button
   (one claim per button, also when the mode does not report the button, as X10 with a side
   button). A claimed button's drag and release are the application's, with the nearest cell
   outside the grid, whatever Shift does meanwhile. Every other press is the owner's, with
   its drag (`MouseMoveEvent::pressed_button` names a button nobody claimed) and its release:
   Shift+press, Shift up, button up gives the owner its mouse-up and the application nothing,
   and a mouse mode set in the middle of a drag changes nothing for that drag.
   What ends a claim: the release, or the loss of focus. Two rules end a claim whose release
   never reached the window (G17). (1) A move event that names no button releases the claimed
   buttons the host names in moves (`HostOs::names_in_moves`: all five on Windows and macOS;
   left, middle and right on Linux). It applies on macOS always, and on Windows and Linux
   only while the claimed button was the only button in play since its press: once another
   button went down or up during the claim, their moves can name no button although one is
   still held, and believing them would release it early and hand its real release to the
   owner. (2) A claimed button the host never names in moves (Linux: the side buttons) is
   released when another button is pressed and released during its claim; nothing else could
   end it.
   **Mode change while claimed:** the claim stays. The drag and the release are encoded with
   the modes then in effect (the release is reported if the new mode reports releases,
   nothing is written if the mode is off) and are still kept from the owner, who never saw
   the press. **Focus loss while claimed:** every claimed button is released to the
   application at the cell of its last report, before the focus report; a release that
   arrives later is nobody's. A claimed button is never left pressed.
5. **Focus:** GPUI's focus events already include window activation
   (`Z/gpui/src/window.rs:3772-3783`), so "terminal focused" = focus handle focused in an
   active window. Losing the focus discards composition and pending dead key, and releases
   the claimed mouse buttons (decision 4).
6. **Copy and Paste keys** (`XF86Copy`, `XF86Paste`; `Z/gpui_linux/src/linux/platform.rs:1480-1481`)
   raise `InputRequest::CopySelection` and paste the clipboard. `InputRequest::Bell` is raised
   for a paste of which sanitisation leaves nothing.
7. **The exit from a composition.** While text is marked, key-downs are left to the input
   method. The input method sees keys before the key listeners on every host, so a key that
   reaches them was declined; if it is Escape or a chord with a modifier that types nothing
   on that host, the composition is discarded (nothing is sent for it). Escape does nothing
   more; a chord is then encoded as usual. Windows: Escape, the Windows key, or exactly one
   of Control and Alt (both is AltGr). macOS: Escape, Control, Command (Option types). Linux:
   Escape, Control, Alt, Super. This is what keeps G16 from swallowing every key until the
   next committed character. Plain keys (letters, Enter, arrows, Backspace) never end a
   composition: they are the input method's.
8. **Every key that no binding takes is the terminal's**, including Alt+F4, Alt+Space and F10
   on Windows: they are encoded and stopped. Keeping them is an app-reserved binding.
9. **Not done here:** middle-click paste from PRIMARY (`App::read_from_primary` exists on
   Linux only, `Z/gpui/src/app.rs:1874-1877`; it belongs with selection), "Send next key to
   terminal", drawing the preedit string.

## 4. Requests to `console-input` (lead applies; nothing was changed there)

| # | Request | Why |
|---|---|---|
| C1 | `encode_key`: for an event whose text comes from a character-producing modifier (`alt_gr`, or a composing Option), under `REPORT_ALL_KEYS` without `REPORT_TEXT`, write the text as plain UTF-8 (or decide otherwise by ADR, F-14). | Removes the special case in `InputState::key_down`; today the encoder alone would make the program type the wrong character. |
| C2 | `pub fn encode_text(text: &str, modes: &TerminalModes, out: &mut Vec<u8>)` for committed text: plain UTF-8 with controls removed; under `REPORT_ALL_KEYS | REPORT_TEXT` the kitty form for text without a key (`CSI 0 ; ; cp:cp u`). | Composed and input-method text has no key. This package sends plain UTF-8 everywhere until the function exists. |
| C3 | `KeyEvent::text` borrowed (`Option<&str>` or `Cow<str>`). | An owned `String` per key event; `InputState` recycles one buffer to avoid the allocation, which a borrowed field would make unnecessary. Low priority. |
| C4 | Alternate scroll (DECSET 1007): `TerminalModes { alt_screen, alternate_scroll }` and wheel → cursor keys in `encode_mouse` or a sibling. | Unless Shift is held, `InputState::scroll` already offers every wheel step to `encode_mouse`, also with no mouse mode set, and leaves the event to the owner only when no mode is set and the encoder wrote nothing. Nothing changes here when the encoder learns it. |
| C5 | Documentation only: `Key::Char` for shifted digits and punctuation arrives as the shifted character without Shift (G9). | The encoder handles it; the kitty key code differs from the specification's. |

## 5. What the owner of `TerminalInput` does

Per terminal: create one `TerminalInput` (its callback receives `InputRequest`s; forward
`Send(bytes)` to the daemon unchanged, non-SGR mouse reports are not UTF-8). Whenever they
change: `set_modes(modes)` from the daemon, `set_grid(cell_size, cols, rows)`,
`set_cursor_cell(..)`. Every `render`: `input.element(grid)` (cell (0, 0) is the child's
top-left corner) and draw `input.composition()` at the cursor. Paste action:
`paste_clipboard`; on `ConfirmPaste` ask, then `paste(text, true, ..)`. App-reserved key
bindings use the key context `TerminalInput` (`TerminalInput && !passthrough` to yield while
`set_passthrough(true)`, effective from the next render); bound actions always run before
the encoder, and every key that no binding takes is encoded and stopped (bind Alt+F4,
Alt+Space, F10 to keep them). The child passed to `element` must not contain a focusable
element: the input handler is registered only for the element's own focus handle, so typed
text would be lost (debug builds assert it). `paste(text, true, ..)` is taken on trust: pass
the text of the `ConfirmPaste` request, not a fresh clipboard read. The owner's mouse
handlers get every gesture whose press the application did not get, complete, and nothing of
the others.

## 6. Cost

An event that sends allocates once: the `Vec` handed to the owner in `InputRequest::Send`
(the owner moves it into the message for the daemon). The `String` inside
`console_input::KeyEvent` is recycled by `InputState` (request C3 would make that
unnecessary). No allocation for mouse motion inside a cell or for an event that sends
nothing. The element adds one hitbox, one input handler, and four mouse listeners per frame,
and paints nothing. Key latency is spec metric M-02 (keypress to photon); this package can
only measure its own share. The figure in the report (0.5 to 2.4 µs per key press over two
runs) is `InputState` alone, in a dev build on a shared machine: it excludes the `Vec` for the owner,
GPUI's event dispatch, the IPC, and the frame. It is not an M-02 result.

## 7. Manual checklist (human, real keyboard; not run by any agent)

Preconditions: a build in which a terminal pane wraps its grid with `TerminalInput::element`
(the next UI package), running Git Bash. To see bytes use `cat -v` (end with Ctrl+D); to set a
mode, `printf` the sequence first, for example `printf '\e[>1u'; cat -v`. Record each line as
pass/fail with the Windows build, the layout, and the ConPTY build (pinned or inbox).

**Windows — layouts and AltGr (spec §14.2)**

- W-1 US layout, `cat -v`: type `a A 1 ! - _ [ {`, Enter, Tab, Backspace, Esc, arrows, Home,
  End, F1–F12, Ctrl+A, Ctrl+[, Ctrl+Space, Alt+A. Expect each exactly once (`a`, `A`, …, `^A`,
  `^[`, `^@`, `^[a`). No character doubled, none missing.
- W-2 German layout: `AltGr+Q` → `@`, `AltGr+7` → `{`, `AltGr+ß` → `\`, `AltGr+E` → `€`.
  Polish (programmers): `AltGr+A` → `ą`, `Shift+AltGr+A` → `Ą`. Swedish: `AltGr+2` → `@`.
  Each once, and never `^[` + letter.
- W-3 German layout, `Ctrl+Alt+Q` with the **left** Control and **left** Alt: also `@`
  (known: indistinguishable from AltGr, G7).
- W-4 Dead keys: German `´` then `e` → `é`; `´` then Space → `´`; `^` then `x` → `^x`;
  `´` then Left arrow then `e` (note what appears). US-International: `'` then `e` → `é`.
- W-5 Same as W-2 and W-4 after `printf '\e[>1u'` (kitty disambiguate), after
  `printf '\e[>8u'` (report all keys: expect `@` as a plain character, F-14), and after
  `printf '\e[>24u'` (expect `^[[113;;64u`). Reset with `printf '\e[<u'`.
- W-6 Japanese IME (Microsoft IME, Hiragana): type `kanji`, Space, Enter → `漢字` once;
  the preedit must not appear in `cat -v` before Enter. Type `nihon` then Esc → nothing.
  Check where the candidate window appears. Repeat with Chinese (Pinyin) and Korean.
- W-7 TSF-only input (G11): Windows voice typing (`Win+H`), the emoji panel (`Win+.`), the
  touch keyboard's handwriting panel. Note for each whether text arrives.
- W-8 Keypad: with `printf '\e='` (application keypad), type keypad `1`, `+`, Enter with Num
  Lock off and on. Expected today: the main-block bytes (G2).
- W-9 Keys of G4: Pause, Scroll Lock, Print Screen, Ctrl+Break. Expected today: nothing.
- W-10 PowerShell 7 with PSReadLine and `cmd`: Ctrl+C at the prompt and during `ping -t`,
  Ctrl+Left/Right, Shift+arrows, F7. Alt+F4, Alt+Space, F10: note whether the window menu or
  the shell gets them (today the shell, unless the application binds them).
- W-11 Alt+numpad code entry (Num Lock on): hold Alt, type `0 2 3 3` on the keypad, release
  Alt → `é`, once. Note what `cat -v` shows while the digits are typed (expected today:
  `^[0 ^[2 ^[3 ^[3` as well, because each digit is an Alt chord: record it).
- W-12 After `printf '\e[>3u'` (kitty flags 1+2) with the Japanese IME: commit a word with
  Enter. The Enter key-up must not arrive as `^[[13;1:3u` (Enter has no release at this
  level; and the key-down was the input method's).
- W-13 Dead key, then Backspace (`´`, Backspace, `e`): note whether `é`, `e`, or `´e`
  arrives and whether the Backspace was sent (`^?`).

**Paste, mouse, focus (any platform)**

- P-1 Copy two lines, paste at a bash prompt: a confirmation is asked, nothing runs before
  it. After `printf '\e[?2004h'`: no confirmation, `cat -v` shows `^[[200~…^[[201~` and `^M`
  between the lines.
- P-2 Paste text containing `ESC [ 2 0 1 ~` (make it with `printf 'a\e[201~b' | clip`): the
  marker must not appear; `a[201~b` arrives.
- M-1 `printf '\e[?1003h\e[?1006h'; cat -v`: move the pointer slowly across one cell → one
  report; press, drag out of the pane, release → the release arrives; wheel one notch → note
  the number of reports (G12). With Shift held: no reports, selection works.
- M-2 Same mode. Hold Shift, press the left button, release Shift, drag, release the button:
  no report at all, and the selection ends at the release. Then press left, press right,
  drag out of the window, release left, release right: `…M …M` and two releases `…m …m`.
  Press left, Alt+Tab away while holding: one release `…m` arrives before `^[[O` (with
  `printf '\e[?1004h'`).
- F-1 `printf '\e[?1004h'; cat -v`: click another pane → `^[[O` once; click back → `^[[I`
  once; Alt+Tab away and back → one of each.

**macOS**

- A-1 Option-as-Meta `Both`: `Option+F` → `^[f`. `None`: `Option+S` → `ß`, `Option+E` then
  `e` → `é`. `Left`/`Right`: expected to behave like `Both` (G1).
- A-2 Hold `a`: it repeats (no accent menu). Japanese IME as W-6. Cmd shortcuts do not reach
  the terminal.
- A-3 `unmarkText`: type `nihon` with the Japanese IME (preedit visible), then click into
  another pane or switch input source. Expected: the preedit text is committed (sent once).
  Note when AppKit calls it at all.
- A-4 `printf '\e[>8u'`, Option-as-Meta `None`: `Option+S` → `ß` as a plain character.

**Linux (X11 and Wayland)**

- L-1 German layout: `AltGr+Q` → `@`. Compose key: Compose `'` `e` → `é`. Dead key as W-4.
- L-2 IBus and Fcitx (Wayland text-input and XIM): as W-6.
- L-3 Keypad with `printf '\e='`: `+ - * /` send `^[Ok ^[Om ^[Oj ^[Oo`; digits do not (G3).
- L-4 X11 and Wayland, Polish or US-International layout (G16): dead key `´`, then
  Control+C. Expected: nothing is sent for the chord (known loss), and Enter and the arrow
  keys work immediately afterwards. Then `´` followed by Escape. Expected by reading
  `x11/client.rs:1184-1189` (Escape does not continue the sequence, so the compose state is
  cancelled and the pending accent is committed): `´` is sent, then `^[`. Note what arrives.
- L-6 Wayland, `printf '\e[?1002h\e[?1006h'; cat -v` (G17): press left, press right, release
  left, drag: the drag must keep arriving and the right button's release must arrive once,
  when it is released. Then hold a side button, click left, release the side button: note
  what arrives (expected: the side button's release at the end of the left click).
- L-5 X11 with an XIM input method: start a composition, click into the terminal with the
  mouse. Expected: the preedit text is discarded.

## 8. Inputs for an ADR (options and this package's recommendation)

1. **TSF or IMM32 on Windows (G11).** Spec §7.4 requires TSF; the pinned GPUI uses IMM32.
   Options: (a) accept IMM32 for M1 and amend §7.4 to "the platform's input-method API as
   GPUI provides it"; (b) carry a TSF implementation as a patch on the GPUI pin; (c) wait
   for upstream. Recommendation: (a) now, decided again after checklist W-6 and W-7. IMM32
   composition and commit work through the same `InputHandler` calls; what TSF adds
   (reconversion, surrounding text) a terminal cannot offer anyway. Voice typing and the
   handwriting panel are the open risk, and W-7 measures it.
2. **win32-input-mode without scan code and virtual key (G2).** ConPTY asks for it; exact
   records need `wVirtualKeyCode`, `wVirtualScanCode` and the extended-key flag, which GPUI
   drops. Options: (a) never answer win32-input-mode and send VT input, which conhost
   translates back (M0-04 measured that it accepts it); **with (a) the clause of spec §7.4
   "including its win32-input-mode where the console host requests it" stays unmet**, and
   native console programs lose key-ups and exact modifier state; (b) synthesise records from the key
   name with `VkKeyScanW`/`MapVirtualKeyW` in the GUI, inexact for keypad, right-hand
   modifiers and non-US layouts; (c) upstream the three fields. Recommendation: (a) for M1,
   (c) as the fix. (b) puts layout tables and Win32 calls in the GUI and is still wrong for
   the cases that matter (keypad, AltGr).
3. **Application keypad on Windows and macOS (G2, G3).** Keypad keys arrive as main-block
   keys. Options: (a) accept: DECKPAM has no effect there, and keypad Enter is Enter;
   (b) upstream a keypad flag; (c) a per-platform raw-input side channel beside GPUI.
   Recommendation: (a) for M1 with the gap in the compatibility matrix, then (b). (c) would
   read input outside GPUI's event order and is not worth it for DECKPAM.
4. **Option-as-Meta per side on macOS (G1).** Spec §7.4 makes it configurable per side; GPUI
   reports no side. Options: (a) offer `None` and `Both` only until GPUI reports the side;
   (b) offer all four and treat `Left`/`Right` as `Both` (what the encoder does with an
   unknown side today); (c) upstream the side. Recommendation: (a) in the settings UI: a
   setting that silently behaves like another is worse than a missing one. Then (c).
5. **F-14: text of a character-producing modifier under kitty flag 8 without flag 16.**
   Options: (a) plain UTF-8 text (implemented here; the only way the text arrives, and how
   input-method text arrives in that mode anyway; cost: the program sees no key event for
   that press); (b) `CSI <produced code point> u` (`CSI 64 u` for `@`): a key event that
   yields the right character, but it names a key that does not exist on the layout and
   breaks programs that map key codes to physical shortcuts; (c) strict `CSI <base> u`
   (`CSI 113 u`): what the protocol text says, and the program types `q`. Recommendation:
   (a). A program that wants both the key and the text sets flag 16 and gets
   `CSI 113;;64u`; one that sets 8 alone has asked for keys, and the least harmful answer to
   "which key is `@`" is to deliver `@`.
6. **`unmark_text` on macOS.** Options: (a) commit the marked text (implemented; AppKit's
   documented contract, and what every text view does); (b) discard, as on Linux, so that a
   preedit string is never sent without an explicit commit. Recommendation: (a), verified
   by checklist A-3. If A-3 shows that AppKit unmarks in situations where the user expects
   the text to vanish, switch to (b): it is one line in `InputState::unmark_composition`.
7. **Releasing claimed mouse buttons when the terminal loses the focus.** Implemented: every
   button whose press the application got is released to it, at the cell of its last mouse
   report, before the focus-out report (decision 4). xterm, by the reviewer's comparison,
   synthesises no release when it loses the focus (not checked against xterm's source in
   this package). Options: (a) synthesise the release (implemented): the button goes up
   where this terminal no longer listens (another window, another pane), so otherwise the
   application keeps a button pressed, a drag-select or a scrollbar drag in a TUI stays
   active, and the claim would have to be kept for a release that may never come; the cost
   is a release the user did not perform, at a cell the pointer may have left; (b) send
   nothing, like xterm, and drop the claim silently: the application is told nothing false,
   and can be stuck in a drag until the next press; (c) keep the claim across the focus loss
   and wait for the real release: correct when it arrives, a stuck button when it does not
   (G17 shows that it often does not). Recommendation: (a). Applications that track mouse
   state already tolerate a release without motion in between, and mode 1004 tells them why.
