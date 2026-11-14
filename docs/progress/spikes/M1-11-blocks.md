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
| The header of a running command contains a zero-size `SecondTicker` element. Its paint keeps **one** timer in GPUI element state; when it fires, the view that painted it is notified. The first delay is the rest of the current second of the running time, every later delay a whole second. | "At most once per second, only while visible." Element state is dropped by GPUI when the element is not painted in a frame, which cancels the timer: a block that ended, or left the viewport, costs nothing. The fixed later delay bounds the rate whatever `now` the caller supplies. |
| The running mark is a glyph that steps once per second (`◐ ◓ ◑ ◒`) in the frame in which the running time changes. With reduced motion it is a static `●`. | A spinner at the display rate would break "at most one frame per second" (spec §2.4 M-07). A running header with no known start and reduced motion shows nothing that changes, and has no ticker. |
| An exit-derived status is shown only if the exit supports it: `Succeeded` needs `Code(0)`, `Failed` needs a non-zero code; anything else is "exit unknown". | Spec §5.4 rule 6. `CommandMeta::status` never produces the other combinations, but `status_presentation` is total and must not turn bad input into a claim. |
| `CopyCommand` and `Rerun` are not offered when no command text was received. | Nothing invented (spec §4.6): there is nothing to copy or to type. |
| Hidden characters become `⟨U+XXXX⟩`: C0/C1 controls, bidirectional controls, zero-width and invisible format characters, line and paragraph separators, tag characters. A grapheme cluster that contains one is taken apart. Variation selectors are left alone. | Spec §13.2, ADR-021 §4. A joiner inside an emoji sequence is shown too; that is the price of "cannot be displayed misleadingly". Look-alike letters and unusual spaces are a different problem and are not handled. |
| Truncation is in terminal columns, by whole clusters and whole marks, with `…` inside the limit; hidden lines are counted (`… 3 more lines`). GPUI's own ellipsis then cuts to the pixel width of the pane. | The first bound is deterministic and testable and protects layout from a 4 KiB command; the second fits the pane. The model is never changed, so `CopyCommand` has the original. |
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
| light | 5.48 (error title) | 5.81 – 6.14, badge 8.31 | 4.34 |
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

## Not covered

- **Start and end clock times** (spec §4.6). `Timestamp` is UTC milliseconds and the UI has no
  time-zone source; a header shows the duration only.
- **Search within block** (spec §4.6): out of scope of the brief; no `BlockAction` for it.
- macOS and Linux: no machine; nothing here is platform-specific except the UI Automation probe.
