# Notes M1-11: block chrome — accessibility tree on a real window, frame requests, contrast

Date: 2026-11-14 · GPUI: Zed v1.28.1, commit `e8bc16ac` (ADR-016) · WP M1-11 ·
code: `crates/console-ui/src/blocks/` · tests: `crates/console-ui/tests/blocks.rs` (headless),
`crates/console-ui/tests/blocks_demo.rs` (demo view, and the one real-window check).

## Result in one paragraph

The chrome is built from GPUI `div`s, driven by plain structs. On a real window the UI
Automation tree, read from another process, has exactly the nodes the chrome intends: 43 of 43,
with the expected control types, names, parents and keyboard-focusable flags, and no node for
the plain-text parts of a header. A header of a closed block asks for no frame; the header of a
running command is drawn again once per second and never more often, also when the caller's
clock stands still. All text pairs of the three theme presets reach WCAG AA; the high-contrast
preset reaches AAA.

## Decisions, and why

| Decision | Reason |
|---|---|
| The header is one accessibility node (`Role::Group`, named by `accessible_label`) with one `Role::Button` child per action. Status, duration, working directory, tag and badge are plain text without nodes. | Spec §7.5 asks for one labelled node per block. A node per part would make a screen reader say every fact twice (the rule of `root.rs`). So the label must say everything that is shown: it includes working directory, environment, "unverified" and the collapsed row count. |
| Ids come from the block id: `console.block.<uuid>.header`, `….action.<name>`, `….collapsed`, `….error`, `….error.text`. One string is the GPUI element id, the UI Automation `AutomationId` and the debug selector. | Headers of several blocks are siblings in the block list; ids must be unique without help from the caller. |
| `command_header` is a `RenderOnce` component behind `impl IntoElement`. | It needs `App::reduce_motion`; the signature of the brief has no place for it. |
| The header of a running command contains a zero-size `SecondTicker` element. Its paint keeps **one** timer in GPUI element state; when it fires, the view that painted it is notified. The first wake-up is at the next whole second of the running time; every later one is on a grid of whole seconds after it, on the executor's clock. | "At most once per second." Element state is dropped by GPUI when the element is not painted in a frame, which cancels the timer: a header that is **not in the element tree** costs nothing. GPUI paints clipped children, so a header that is only scrolled out of sight still wakes its view: the block list must virtualise. One wake-up per grid point bounds the rate whatever `now` the caller supplies later; a timer that fires late is followed by the next grid point, so lateness does not add up and no second is skipped. |
| The running mark is a glyph that steps once per second (`◐ ◓ ◑ ◒`) in the frame in which the running time changes. With reduced motion it is a static `●`. | A spinner at the display rate would break "at most one frame per second" (spec §2.4 M-07). A running header with no known start and reduced motion shows nothing that changes, and has no ticker. |
| An exit-derived status is shown only if the exit supports it: `Succeeded` needs `Code(0)`, `Failed` needs a non-zero code; anything else is "exit unknown". | Spec §5.4 rule 6. `CommandMeta::status` never produces the other combinations, but `status_presentation` is total and must not turn bad input into a claim. |
| `CopyCommand` and `Rerun` are not offered when no command text was received. | Nothing invented (spec §4.6): there is nothing to copy or to type. |
| Hidden characters become `⟨U+XXXX⟩`: C0/C1 controls, bidirectional controls, zero-width and invisible format characters, line and paragraph separators, tag characters, the specials `U+FFF0–FFFB`, ideographic variation selectors, and any character that stands alone and has no width. A grapheme cluster that contains one is taken apart. `U+FE0E`/`U+FE0F` stay only directly after an emoji base; every other variation selector is marked. | Spec §13.2, ADR-021 §4. A joiner inside an emoji sequence is shown too; that is the price of "cannot be displayed misleadingly". A selector after a letter or a digit shows nothing and only makes two commands differ. Look-alike letters and unusual spaces are a different problem and are not handled. |
| Text is bounded in every unit that costs something: lines and terminal columns (arguments), code points per cluster (8, then `⟨+⟩`), bytes per line (1024), bytes per accessible label (4096; fallback text 16 KiB), and bytes read (4 KiB per line, 64 KiB per text). A line is segmented only until it is full. Every untrusted string is drawn in a container that hides its overflow. GPUI's own ellipsis then cuts to the pixel width of the pane. | Columns alone bound nothing: a letter with 10,000 combining marks is one column wide, and a fallback text may be 1 MB (spec §8.2). The work must be that of what is shown, on every render. The model is never changed, so `CopyCommand` has the original. |
| The accessible label says what Console asserts first (status, exit code, duration, environment, trust, collapsed rows) and then names and quotes what a program supplied: `directory: "…"`, `command: "…"`. | Command text cannot be heard as a status: the command `true, failed, exit code 1` is announced after the real status and inside `command: "…"`. The visible header separates the two by layout. |
| `command_header_from` and `error_block_from` draw content the caller computed earlier (`Arc<HeaderContent>`, `&ErrorContent`). Part selectors are built only when GPUI records them (debug builds with test support). | Spec §7.2: cache by block revision. `header_content` need not run on every render. |
| `generic_output_header` is a 1 px line with no text and no node. | Spec §4.6: "a continuous terminal region … with no invented metadata". The output region below is already a named `Terminal` node (M1-05). |
| `error_block` and `collapsed_notice` take the block id; the notice emits `BlockAction::ToggleCollapse` through the same callback type as the header. | Unique ids; one handler in the block list. |

## Real-window check (required test 9)

`CONSOLE_BLOCKS_DEMO=1`, test `six_header_states_are_readable_through_ui_automation`, one run.

| | |
|---|---|
| Machine | Windows 10 Home 22H2 (19045), two displays: primary 1920×1080 at x = 0, secondary 1920×1080 at x = −1920 |
| Window | title `blocks_demo`, opened with `focus: false` (`SW_SHOWNOACTIVATE`) on the secondary display; UI Automation bounds `-1468,121 1016×799` |
| Foreground | `GetForegroundWindow()` was **not** the demo window when the tree was read |
| Reader | `powershell.exe` child (no console window), `System.Windows.Automation`, control view; read-only |
| Time | the whole test (application start, window, probe, quit): 1.78 s |
| Content | six headers (running, succeeded, failed · exit 101, interrupted, exit unknown without command text, unverified in WSL and collapsed), one collapsed-rows notice, one error block |

The run was made before the review round and was not repeated in it (headless only, as the
lead asked). The names below are those of that run; since then the label says the asserted
facts first and quotes the command (`failed, exit code 101, 3 minutes 5 seconds, command:
"cargo clippy -- -D warnings"`). Roles, ids, parents and the node set are unchanged, and the
check compares with `accessible_label`, so it follows the new order when it is run again.

Read and compared field by field with what the same functions give in-process:

- 6 headers: `ControlType.Group`, keyboard-focusable, child of the window, name = `accessible_label`,
  for example `cargo clippy -- -D warnings, failed, exit code 101, 3 minutes 5 seconds` and
  `make -j8 all, succeeded, 12 seconds, in /home/u/app, WSL Ubuntu, unverified, output collapsed, 12,000 rows`.
- 34 actions: `ControlType.Button`, keyboard-focusable, child of their header, names
  `Collapse output` / `Expand output`, `Copy command`, `Copy output`, `Rerun`, `Bookmark`,
  `Export`. The header without command text has four, the others six.
- 1 notice: `ControlType.Button`, `11,980 rows hidden, show all rows`.
- 1 error block: `ControlType.Group`, not focusable, `Unsupported content, kind console.chart`;
  its text: `ControlType.Text`, name `parse 12.4` + line feed + `render 8.1`.
- No other element whose id starts with `console.block.`.

Not checked on the real window: Narrator or NVDA speech, the `Rerun` description, key presses
(sending input is not allowed while the machine is in use; activation is tested headless).

## Frames (headless, simulated time)

| Case | Renders in the period |
|---|---|
| Finished, interrupted or exit-unknown header, 10 s | 0, and 0 next-frame requests |
| Running, window opened 300 ms into the command, 10 s | 10: at 1 s, 2 s, … 10 s of running time |
| Running, 25 other renders in 5 s | 5 for the clock (plus the 25) |
| Running, the caller's clock never advances, 5 s | 5 |
| Running, then finished, 5 s more | 0 |
| Running, header removed from the tree, 5 s | 0 |
| Running, header in the tree but clipped to no height, 5 s | 5: clipping is not enough |
| Running, every timer up to 250 ms late (300 ms steps), 12 s | 12: every second from 1 to 12 shown once, none skipped |
| Running, start unknown, reduced motion, 5 s | 0 |

The test platform cannot observe the real platform's frame source; see M1-05, "Idle".

## Cost (indicative only)

Dev profile (`console-ui` at `opt-level = 0`, GPUI at `opt-level = 1`), headless test platform
(placeholder text system, no GPU), machine busy with other builds. Not a pass or fail of M-04.

- `header_content`: 18 µs per header (mean of 6,000 calls).
- One frame of 30 full headers (render, layout and paint; a full header is about 30 GPUI
  elements): 16.2 ms mean over 200 frames, 0.54 ms per header.

A closed header costs nothing between changes. If headers show up in a release measurement of
the block list, the per-block element subtree can be cached by `(block revision, width)`.

## Contrast (WCAG 2), lowest pair first

| Preset | Lowest text pair | Status and badge pairs | Focus ring on header |
|---|---|---|---|
| dark | 7.15 (error title) | 7.58 – 13.81, badge 9.83 | 8.34 |
| light | 5.13 (note in an error block; error title 5.48) | 5.81 – 6.14, badge 8.31 | 4.34 |
| high contrast | 8.65 (failed, error title) | 8.65 – 21.00, badge 16.13 | 19.56 |

`BlockTheme::text_pairs` lists every pair the elements draw; the tests walk that list and
assert 4.5 for every pair of every preset, 7 for the high-contrast preset, and 3 for the focus
ring. The ratios in the table were computed once with the same formula in a script; the tests
assert the thresholds, not these values.

## Deliberate defects

Ten defects were put into the code at once (timer delay, header tab stop, status table, the
bidirectional range, action filter, a low-contrast colour, the badge condition, the tick
condition, the error-text bound, the preview limit): 35 tests failed, at least one per defect.
The defects were reverted.

In review round 1, thirteen more, one per fix (no cluster limit, no byte limit, no line scan
limit, no text scan limit, the glyphs of success and failure swapped, the status text child
removed, "one second after paint" for the next tick, no clip, the emoji selectors not treated
as selectors, the error-note pair removed, the command first in the label, no label bound, no
bound on the spoken fallback text): 29 tests failed. Two defects were **not** caught at first:

- *The old tick rule.* The test meant to catch it advanced time with `advance_clock`, which
  runs every timer at its exact time, so no timer was ever late and both rules behaved alike.
  The test now moves the scheduler's clock without running anything and runs the due timers
  afterwards, as a busy UI thread does.
- *No label bound.* No test input made the bounded parts of a label add up to more than the
  limit. One does now.

With those two tests, the three defects that had no test of their own were put in again:
exactly three tests failed, one per defect. All defects were reverted.

## Review round 1

The review found two blockers and seven follow-ups; all nine are done. No window was opened.

| Finding | What changed | Pinned by |
|---|---|---|
| 1. Text bounded in columns only: one cluster may hold any number of combining marks; 1 MB of fallback text reached layout and the accessibility tree; a whole line was segmented before it was cut; no clip | Limits as named constants: `MAX_CLUSTER_CODE_POINTS` 8 (then `⟨+⟩`), `MAX_LINE_BYTES` 1024, `MAX_LABEL_BYTES` 4096, `ERROR_SPOKEN_MAX_BYTES` 16 KiB, `MAX_LINE_SCAN_BYTES` 4 KiB, `MAX_TEXT_SCAN_BYTES` 64 KiB. A line is segmented lazily until it is full; text behind the scan limits is not read (hidden lines are then "at least N"). A host path is decoded from its end only. Every untrusted string is drawn through `untrusted_text` (overflow hidden); header and error block hide their overflow too. | Zalgo with 10,000 marks; a 1 MiB line (201 clusters segmented for 200 columns, at most 64 KiB read); a byte bound on every string and label of a header and an error block for six hostile megabyte texts; text behind the limits cannot change the result; a headless megabyte error block is no taller than twenty lines. |
| 2. No test pinned a glyph or that the status has glyph and words | — | Glyph per status, and status to glyph, as tables; `status_face` per state; in the painted header the status part holds an icon of one character before a text of the right length, for five states and reduced motion. |
| 3. "Only while visible" overstated | Docs say what holds: not in the element tree means no wake-up; the block list must virtualise. | A header clipped to no height still wakes its view at 1 Hz. |
| 4. Content computed on every render; part ids formatted eagerly | `command_header_from(block, Arc<HeaderContent>, …)`, `error_block_from(block, &ErrorContent, …)`; part selectors are built inside the `debug_selector` closure. | A header drawn from cached content ignores later changes of the model. |
| 5. Command text could impersonate status words in the label | Asserted facts first, then `directory: "…"`, then `command: "…"` last. | A command and a directory that try it. |
| 6. Variation selectors, `U+FFF0–FFF8` | Marked, except `U+FE0E`/`U+FE0F` directly after an emoji base; a lone character without width is marked too. | Table. |
| 7. Contrast pair missing | `(muted_text, error_background)` is in `text_pairs`: 7.43 dark, 5.13 light, 21 high contrast. | The AA test walks the list. |
| 8. A late timer delayed every later tick | Wake-ups on a fixed grid of whole seconds; `next_tick`. | Timers up to 250 ms late for 12 s: seconds 0 to 12 each shown once. |
| 9. `Rerun` note | `BlockAction` and the module docs say: the original text may hold line feeds and bidirectional controls; insert it without submitting. | — |
| Found while fixing: in edition 2024 a function returning `impl IntoElement` borrows from every reference it takes, so an element could not outlive the `&BlockTheme` or `&CommandHeaderModel` it was built from | The element functions return `impl IntoElement + use<F>` (or `use<>`); the callback is a named type parameter. Call sites are unchanged. | Every element function is called with temporaries and its result required to be `'static`. |

## Not covered

- **Start and end clock times** (spec §4.6). `Timestamp` is UTC milliseconds and the UI has no
  time-zone source; a header shows the duration only.
- **Search within block** (spec §4.6): out of scope of the brief; no `BlockAction` for it.
- macOS and Linux: no machine; nothing here is platform-specific except the UI Automation probe.
