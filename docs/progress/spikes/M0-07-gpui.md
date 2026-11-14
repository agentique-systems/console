# Spike M0-07: pinned GPUI on this machine — build cost, headless tests, AccessKit

Date: 2026-11-14 · GPUI: Zed v1.28.1, commit `e8bc16ac` (ADR-016) · Host: Windows 10 Home 22H2
(19045), 12 cores, 16 GB RAM · Rust 1.97.1 (pinned) · `cargo-slot`: 1 slot, 7 jobs, shared
target directory `%LOCALAPPDATA%\console-dev\target-slot-1`.

## Results

| Question | Result |
|---|---|
| Does the pinned GPUI compile on Rust 1.97.1? | **Yes.** `check`, `clippy`, test build and dev build all succeed. No toolchain change is needed. |
| Does it run on this machine? | **Yes.** DirectX 11 window titled "Console"; window on screen 0.6–0.7 s after process start (debug build). |
| Do `#[gpui::test]` tests run headless on Windows? | **Yes.** No window, no GPU; 7 headless tests in 0.03 s each under `nextest`. |
| AccessKit on Windows | **Verified at runtime.** UI Automation tree read from another process. |
| AccessKit on macOS | **Present in source, unverified** (pending CI). |
| AccessKit on Linux | **Present in source, unverified** (pending CI). Compiled only with the `wayland` or `x11` feature. |
| AccessKit in headless tests | **Absent.** The GPUI test platform never builds a tree. |
| `cargo deny check licenses` | **Passes.** No licence failure from the GPUI tree. The check has a blind spot (below). |

Not tested: screen readers themselves (Narrator, NVDA), keyboard focus reporting (the
placeholder has no focusable element), frame time, release builds, Linux and macOS.

## Build cost (measured)

All commands ran through `cargo-slot` with 7 jobs, dev profile (`opt-level = 1` and no debug
info for dependencies, `CARGO_INCREMENTAL=0`). Memory was sampled every 1.5 s as the sum of
the working sets of `rustc`, `cargo` and `link`. Sizes are the growth of the slot target
directory during the command; only one cargo runs at a time, so the growth is this command's.

| # | Command | Cargo time | Target growth | Peak build memory (largest `rustc`) | Lowest free RAM |
|---|---|---|---|---|---|
| 1 | `check -p console-ui` (first GPUI compile) | 1 m 30 s | +0.50 GB | 2.64 GB (2.51 GB) | 0.87 GB |
| 2 | `check -p console-ui -p console --all-targets` | 27 s | +0.14 GB | 1.09 GB (0.74 GB) | 1.29 GB |
| 3 | `nextest run -p console-ui -p console` (first code generation) | 2 m 07 s | +0.76 GB | 2.97 GB (2.34 GB) | 0.31 GB |
| 4 | `build -p console` (first build of the binary) | 37 s | +0.20 GB | 1.75 GB (1.22 GB) | 1.60 GB |
| 5 | `build -p console` after a change in `console-ui` | 2.4 s | 0 | 0.13 GB | — |
| 6 | `clippy -p console-ui -p console --all-targets` | 4.0 s | — | — | — |

Conditions that matter when reading the table:

- **Row 1 is not fully cold.** The slot already held 2.05 GB from earlier work (1.44 GB of it
  release-profile tool installs). 256 compile units ran, including `gpui`, `gpui_windows` and
  `gpui_platform`; foundation crates such as `proc-macro2`, `quote` and `cfg-if` were already
  in the slot and were not rebuilt. Before row 1 the manifest was the one on `main`.
- **Row 4 is not a cold build.** It ran after row 3, which had already generated code for
  almost the whole tree; only about 25 units compiled. The cold cost of a dev build is close
  to row 3. A cold `build -p console` on an empty target directory was not measured, because
  that would have meant wiping the slot the other workers share.
- **Lowest free RAM** is for the whole machine, with other workers and Claude Code running.
  0.31 GB free during row 3 means GPUI code generation at 7 jobs leaves no headroom on 16 GB.

Totals and sizes:

- Slot target directory: 2.05 GB before row 1, 4.10 GB at the end. 1.59 GB of the growth is
  from the commands above; the rest is other workers. `debug\deps` is 2.25 GB.
- Free space on C: went from 32.6 GB to 29.4 GB (target growth, registry downloads for the
  Linux crates, and other workers).
- `console.exe` (dev profile): **13.87 MB** (14,546,432 bytes), PDB 8.23 MB.
- `cargo tree -p console-ui | wc -l`: **732** lines, 323 distinct packages (host target, with
  dev-dependencies). It was 592 lines with the manifest on `main`.
- `Cargo.lock`: 614 → 721 packages. The increase is the Linux backend tree that the `wayland`
  and `x11` features bring in, plus the `test-support` dev-dependencies.
- Running app, idle, debug build: working set 51 MB, private bytes 81 MB.

Two things that cost disk:

- **GPUI is compiled once per feature set.** `test-support` is a dev-dependency feature, so
  tests and `clippy --all-targets` use one GPUI build and `build -p console` uses another.
  The slot holds three `libgpui-*.rlib` files (46–48 MB each, plus 21 MB metadata each) after
  three different package selections (`-p console-ui -p console` tests, `-p console-ui`
  tests, `-p console` build). The likely cause is that feature unification differs per
  selection; this was not isolated. Using one selection, `-p console-ui -p console`, for all
  UI gates avoids extra copies.
- **The slot size cap differs per worktree.** `.console-dev/env.json` is generated in each
  worktree from the free disk space at that moment: this worktree got `slot_max_gb = 8`,
  `main` has 10. `cargo-slot` wipes the shared slot when it exceeds the caller's cap, so the
  worker with the lowest cap decides for everyone. The slot is at 4.1 GB now.

## Bootstrap that compiles at this revision

```rust
use gpui::{App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

gpui_platform::application().run(move |cx: &mut App| {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None, size(px(1100.), px(700.)), cx,
        ))),
        titlebar: Some(TitlebarOptions { title: Some("Console".into()), ..Default::default() }),
        ..Default::default()
    };
    match cx.open_window(options, |_window, cx| cx.new(|_| RootView::new(channel))) {
        Ok(_) => cx.activate(true),
        Err(_) => cx.quit(),
    }
});

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { .. }
}
```

- `Application::run` returns when the app quits on Windows (`PostQuitMessage`). On macOS the
  process is terminated instead, so code after `run` does not execute there.
- The default `QuitMode` quits when the last window closes on Windows and Linux, and only on
  an explicit quit on macOS.
- `gpui_windows` panics at start if DirectX cannot be initialised, and starts without windows
  when the process cannot show any (for example over SSH).
- The opt-out from accessibility is `Application::new_inaccessible(platform)`. The brief named
  it `Application::inaccessible()`, which does not exist at this revision. Console does not
  use it.

## Headless test pattern

`crates/console-ui/tests/root_view.rs` documents it. In short:

```toml
[dev-dependencies]
gpui = { workspace = true, features = ["test-support"] }
```

```rust
#[gpui::test]
fn root_view_renders_headless(cx: &mut TestAppContext) {
    let window = cx.update(|cx| open_main_window(cx, &AppOptions::default())).unwrap();
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();

    let status = window.read_with(&cx, |root, _| root.daemon_status()).unwrap();
    let bounds = cx.debug_bounds("console.status-bar.daemon"); // set by `.debug_selector(..)`
}
```

- Only `gpui` needs `test-support`. `gpui_platform` does not for these tests.
- `App::open_window` draws one frame before it returns. `cx.simulate_resize(size)` followed by
  `run_until_parked()` lays the window out again.
- `debug_selector` records bounds only in debug builds of GPUI with `test-support`; in the
  shipped app it is a no-op.
- `TestAppContext` has no real text system, so text has placeholder metrics. Assert layout
  relations, not glyph sizes.
- The tests were checked against a deliberately broken view (wrong role, status bar moved,
  wrong text): 5 of them failed, as they should.

## AccessKit

GPUI builds one AccessKit tree per window during prepaint (`crates/gpui/src/window/a11y.rs`)
and gives it to the platform adapter. An element is included only if it has **both an id and
a role**. API used: `.id(..)`, `.role(Role::..)`, `.aria_label(..)`, `.aria_value(..)`,
`.aria_level(..)`, and `.accessibility_id(..)` (exposed outside the process as UI Automation
`AutomationId`, `AXIdentifier`, or AT-SPI `AccessibleId`). The tree is built only after an
assistive-technology client connects; GPUI then forces a frame.

Versions in `Cargo.lock`: `accesskit` 0.24.1, `accesskit_consumer` 0.38.0, `accesskit_windows`
0.34.0, `accesskit_macos` 0.26.3, `accesskit_unix` 0.22.1.

### Windows: verified at runtime

`crates/console-ui/tests/uia_probe.ps1` starts `console.exe`, reads the UI Automation tree
from a separate PowerShell process with `System.Windows.Automation`, closes the window with
`WM_CLOSE`, and always stops the process. Result on this machine (exit code 0, "PASS"):

| AutomationId | Control type (localized) | Name | Parent |
|---|---|---|---|
| (window, class `Zed::Window`, framework `AccessKit`) | Window | `Console` | — |
| `console.sidebar` | Group (navigation) | `Sidebar` | window |
| `console.sidebar.heading` | Text (heading) | `Workspaces` | `console.sidebar` |
| `console.content` | Group (main) | `Content` | window |
| `console.status-bar` | StatusBar (status) | `Status bar` | window |
| `console.status-bar.daemon` | Text (text) | `Daemon: disconnected` | `console.status-bar` |

The full tree was available 0.63–0.78 s after process start. After `WM_CLOSE` the process
exited by itself with code 0. No `console.exe` process was left running.

Source: `gpui_windows/src/window.rs` (`a11y_init` creates `accesskit_windows::Adapter`),
`gpui_windows/src/events.rs` (`handle_wm_getobject`, `update_window_focus_state`).

### Two defects this run found

1. **A `Role::Label` node is named by its value, not its label.** The first run showed the
   daemon status with an empty `Name`. `accesskit_consumer` reads the name of a label node
   from `value` (`label_comes_from_value`), so `.role(Role::Label).aria_label(..)` gives a
   nameless node. A unit test on `Node::label` had passed. Fixed with `text_node()` (label
   role, text as value); the unit tests now assert the name the way AccessKit computes it, and
   `labelled()` rejects `Role::Label` in debug builds. Later UI work must follow this rule.
2. **`Process.MainWindowHandle` is the wrong window.** `console.exe` is still a
   console-subsystem program, so Windows attaches a console window to the same process id and
   starts `conhost.exe` as its child. The first version of the probe inspected that console
   window. The probe now selects the window by class and does not count `conhost.exe` as a
   spawned process. Both effects go away with the GUI-subsystem work of a later milestone.

### Headless tests: no tree

`TestWindow` keeps the default no-op `PlatformWindow::a11y_init`, so accessibility is enabled
but never activated: `Window::is_a11y_active()` is false and `Window::debug_a11y_tree_json()`
returns `None`. The test `test_platform_builds_no_accessibility_tree` pins this and will fail
when a GPUI upgrade changes it. Until then:

- role, name and external id are asserted per element, through the public
  `Element::a11y_role` and `Element::write_a11y_info` (unit tests in `src/root.rs`);
- the assembled tree is asserted by the probe above, which needs a desktop session and is not
  part of `nextest`.

### macOS: present in source, unverified (pending CI)

`gpui_macos/Cargo.toml` depends on `accesskit_macos` unconditionally.
`gpui_macos/src/window.rs`: `a11y_init` creates
`accesskit_macos::SubclassingAdapter::for_window`; `a11y_tree_update` raises the queued
events. `console-ui` enables `font-kit` on macOS: without it `gpui_macos` uses a no-op text
system and draws no text. Building `gpui_apple` without `runtime_shaders` runs `xcrun metal`,
so the build needs the full Xcode, not only the command-line tools.

### Linux: present in source, unverified (pending CI)

`gpui_linux/Cargo.toml` makes `accesskit_unix` optional and enables it only through the
`wayland` or `x11` feature. With the workspace's `default-features = false` and no feature, a
Linux build has no window backend and no accessibility adapter. `console-ui` therefore enables
both features on Linux. `gpui_linux/src/linux/x11/window.rs` and `.../wayland/window.rs`:
`a11y_init` creates `accesskit_unix::Adapter` (AT-SPI over D-Bus).

## `cargo deny`

- `cargo deny check licenses`: **`licenses ok`**, for the six targets in `deny.toml`. One
  warning: the allowance `Unicode-DFS-2016` is never matched.
- **Blind spot.** `deny.toml` has `[licenses.private] ignore = true`. 20 of the 21 Zed crates
  in the lockfile are `publish = false`, so the check skips all of them except `gpui`. Their
  manifests were read by hand: all 21 declare `Apache-2.0`. With a scratch copy of the
  configuration that sets `ignore = false`, the check still reports `licenses ok`. Most of
  Zed's application crates are GPL, so a future pin that pulled one in would not be flagged
  today.
- `cargo deny check sources`: **fails**, 16 errors, four git sources outside `allow-git`:
  `github.com/gfx-rs/wgpu` (11 crates), `github.com/zed-industries/font-kit` (1),
  `github.com/zed-industries/oo7` (1), `github.com/zed-industries/xim-rs` (3). The first three
  were already in the lockfile on `main`; `xim-rs` is new, from the `x11` feature. The lockfile
  also lists `zed-scap` (`github.com/zed-industries/scap`), an optional dependency that is not
  in the checked graph.

## Zed's `[patch.crates-io]` entries

They do not apply to Console. Of the patched crates, the GPUI tree uses `async-task` (now
4.7.1 from crates.io) on every platform and `calloop` on Linux. Windows builds, tests and runs
without the patches. Linux with the unpatched `calloop` is unverified.

## Follow-ups

- Run the three backends in CI; run `uia_probe.ps1` on the Windows runner, and write the
  equivalent checks for macOS (AX API) and Linux (AT-SPI).
- Test with Narrator and NVDA once there is real content and a focusable element.
- Measure frame time when a rendering path exists (M1).
