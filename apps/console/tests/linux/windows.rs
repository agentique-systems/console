//! Scenario K on the Linux desktop (spec §4.6, §7.6, §10.4, §18 Scenario K, F-032): the checks
//! of `tests/scenarios.ps1 -Scenario K`, with bash for PowerShell and `stty size` for the
//! console's window size, read through AT-SPI.
//!
//! *New window* from the palette opens a second window of the same process on the same view; a
//! command's output shows in both; a program reading lines in a live cell gets keys from both
//! windows, interleaved, each once and in order; `stty size` follows the window that typed
//! last; the other window letterboxes the live screen (or clips it); finished output wraps to
//! each window's width; the other window says "Another window is typing"; after *Quit*
//! (Ctrl+Shift+Q) and a new start both windows come back where they were. Screenshots
//! `k-1-two-windows`, `k-2-size-follows`, `k-3-restored` (of the whole screen: both windows).

use super::desktop::Kind;
use super::driver::{Driver, starting, wait_for, wait_until};

const FIRST: &str = "Console";
const SECOND: &str = "Console (2)";

/// Where the two windows go: side by side on the 1920 × 1080 screen of the farm's X server.
const FIRST_PLACE: (i32, i32, u32, u32) = (0, 0, 1100, 860);
const SECOND_PLACE: (i32, i32, u32, u32) = (1140, 0, 640, 860);

/// The function the reading program is: each line read is printed back with the terminal size.
const KLOOP: &str = "kloop() { while read -r l; do [ \"$l\" = end ] && break; echo \"got:$l size:$(stty size)\"; done; }";

/// Runs Scenario K; returns the number of failed checks (0: all passed).
pub(crate) fn run(d: &mut Driver) -> usize {
    if d.desktop.kind == Kind::Sway {
        // Windows are placed and told apart through X11 (`xdotool`); sway's pass is Scenario A.
        println!("SKIP: Scenario K runs on X11");
        return 0;
    }
    if !d.start() {
        d.check("K", "the window opens", false, "no window or no accessibility tree");
        return d.finish();
    }
    scenario_k(d);
    // Quit closes every window (the driver's close is for one).
    if d.pid().is_some() {
        d.use_window(FIRST, 10);
        d.keys("ctrl+shift+q");
        d.wait_exit(20);
    }
    d.finish()
}

/// The line `got:<text> size:<rows> <cols>` of the live screen of the window in use.
fn got(d: &Driver, text: &str) -> Option<String> {
    let screen = d.live_text(None)?;
    let prefix = format!("got:{text} size:");
    screen.lines().map(str::trim_end).find(|line| line.starts_with(&prefix)).map(str::to_owned)
}

/// The columns of a `got:` line.
fn cols(line: Option<&str>) -> Option<u32> {
    line?.rsplit(' ').next()?.parse().ok()
}

/// The live screen's text of the window in use: its lines without trailing blanks, blank lines
/// left out.
fn screen_text(d: &Driver) -> String {
    let text = d.live_text(None).unwrap_or_default();
    text.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

/// The widths of the live screen and of the pane's cells region of the window in use.
fn screen_and_cells(d: &Driver) -> Option<(i32, i32)> {
    let screen = d.live_screens(None).into_iter().next()?;
    let cells = d.by_id("console.pane.cells")?;
    Some((d.rect(&screen)?.width, d.rect(&cells)?.width))
}

/// Types `text` into the live cell of window `title` (a click on its live screen gives it the
/// keyboard first), then Return with `enter`.
fn type_into(d: &mut Driver, title: &str, text: &str, enter: bool) {
    d.use_window(title, 10);
    if let Some(screen) = d.live_screens(None).into_iter().next() {
        d.click(&screen);
    }
    if !text.is_empty() {
        d.type_text(text);
    }
    if enter {
        d.keys("Return");
    }
}

fn scenario_k(d: &mut Driver) {
    let header = wait_for(180, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.check(
        "K",
        "a notebook opens with the default profile's kernel",
        header.is_some(),
        d.name_of("console.pane.header"),
    );
    if header.is_none() {
        return;
    }
    d.use_window(FIRST, 10);
    let (x, y, width, height) = FIRST_PLACE;
    d.place(x, y, width, height);

    // A second window, from the palette (spec §3.1: every command is there).
    wait_until(15, || d.editor_focused(None));
    d.keys("ctrl+shift+p");
    d.type_text("New window");
    d.keys("Return");
    let second = d.use_window(SECOND, 30);
    d.check("K", "New window opens a second window of the same process", second, "");
    if !second {
        return;
    }
    let (x, y, width, height) = SECOND_PLACE;
    d.place(x, y, width, height);
    let header_b = wait_for(60, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.use_window(FIRST, 10);
    let header_a = d.name_of("console.pane.header");
    d.check(
        "K",
        "the second window shows the same notebook",
        header_b.as_deref() == Some(header_a.as_str()),
        format!("A: {header_a}; B: {header_b:?}"),
    );

    // One surface in two windows: what runs in one shows in both.
    let shared = d.run_in(None, "echo k-shared", 60);
    let in_a = shared.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("k-shared")))
    });
    d.use_window(SECOND, 10);
    let in_b = shared.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("k-shared")))
    });
    d.check(
        "K",
        "a command run in one window shows in both",
        in_a.is_some() && in_b.is_some(),
        format!("A: {in_a:?}; B: {in_b:?}"),
    );
    d.desktop.shot("k-1-two-windows", None);

    // A program reads lines in a live cell both windows show, and prints the terminal size.
    d.use_window(FIRST, 10);
    let defined = d.run_in(None, KLOOP, 60);
    d.check(
        "K",
        "the reading function is defined",
        defined.as_ref().is_some_and(|h| h.is("succeeded")),
        format!("{defined:?}"),
    );
    wait_until(15, || d.editor_focused(None));
    d.type_text("kloop");
    d.keys("Return");
    let running = wait_for(30, || d.header_of(None, "kloop").filter(|h| h.is("running")));
    d.check("K", "it runs in a live cell", running.is_some(), format!("{running:?}"));
    if running.is_none() {
        return;
    }
    d.use_window(SECOND, 10);
    wait_until(15, || !d.live_screens(None).is_empty());

    // The size follows the window that typed (spec §7.6), not the one with the focus.
    type_into(d, FIRST, "a1", true);
    let a1 = wait_for(20, || got(d, "a1"));
    type_into(d, SECOND, "b1", true);
    // Spec §4.6: the window that did not type says another one did (for 10 s).
    d.use_window(FIRST, 10);
    let typing = wait_for(5, || d.by_id("console.pane.typing").map(|node| node.name));
    d.use_window(SECOND, 10);
    let quiet = d.by_id("console.pane.typing").is_none();
    d.check(
        "K",
        "the other window says another window is typing",
        typing.as_deref() == Some("Another window is typing") && quiet,
        format!("A: {typing:?}; B shows it too: {}", !quiet),
    );
    let b1 = wait_for(20, || got(d, "b1"));
    let (cols_a, cols_b) = (cols(a1.as_deref()), cols(b1.as_deref()));
    d.check(
        "K",
        "stty size follows the window that typed",
        matches!((cols_a, cols_b), (Some(a), Some(b)) if a > b),
        format!("after A typed: {a1:?}; after B typed: {b1:?}"),
    );
    d.use_window(FIRST, 10);
    let box_a =
        wait_for(10, || screen_and_cells(d).filter(|(screen, cells)| screen < &(cells - 20)));
    d.check(
        "K",
        "the wider window letterboxes the narrower terminal",
        box_a.is_some(),
        format!("A: screen and cells {:?}", screen_and_cells(d)),
    );
    d.desktop.shot("k-2-size-follows", None);

    // Interleaved keys from both windows: one line, each key once, in order.
    type_into(d, FIRST, "x", false);
    type_into(d, SECOND, "y", false);
    type_into(d, FIRST, "z", false);
    type_into(d, SECOND, "", true);
    let xyz = wait_for(20, || got(d, "xyz"));
    d.check(
        "K",
        "keys from both windows arrive once each, in order",
        xyz.is_some(),
        screen_text(d),
    );
    let same = wait_for(10, || {
        d.use_window(FIRST, 10);
        let a = screen_text(d);
        d.use_window(SECOND, 10);
        let b = screen_text(d);
        (!a.is_empty() && a == b).then_some(a)
    });
    d.check("K", "both windows show the same screen", same.is_some(), screen_text(d));
    // A types again: its size again; the narrow window now clips the wider terminal.
    type_into(d, FIRST, "a2", true);
    let a2 = wait_for(20, || got(d, "a2"));
    d.check(
        "K",
        "the size follows A again when A types",
        cols(a2.as_deref()) == cols_a,
        format!("{a2:?}"),
    );
    d.use_window(SECOND, 10);
    let box_b = wait_for(10, || screen_and_cells(d).filter(|(screen, cells)| screen > cells));
    d.check(
        "K",
        "the narrower window clips the wider terminal",
        box_b.is_some(),
        format!("B: screen and cells {:?}", screen_and_cells(d)),
    );
    type_into(d, FIRST, "end", true);
    let done = wait_for(30, || d.header_of(None, "kloop").filter(|h| !h.busy()));
    d.check("K", "the program ends", done.is_some(), format!("{done:?}"));

    // Finished output wraps to each window's width (spec §7.6).
    d.use_window(FIRST, 10);
    if let Some(editor) = d.within(None, "console.input-editor") {
        d.click(&editor);
    }
    let long = d.run_in(None, "printf 'k%.0s' $(seq 150); echo", 60);
    let mut heights = Vec::new();
    for title in [FIRST, SECOND] {
        d.use_window(title, 10);
        let height = long.as_ref().and_then(|h| {
            let id = format!("console.cell.{}.output.0", h.cell);
            wait_for(15, || {
                let node = d.by_id(&id)?;
                d.text(&node).filter(|t| t.contains("kkkk"))?;
                d.rect(&node).map(|r| r.height)
            })
        });
        heights.push(height.unwrap_or(-1));
    }
    d.check(
        "K",
        "finished output wraps to each window (the narrow one is taller)",
        heights[0] > 0 && heights[1] > heights[0],
        format!("A: {} px, B: {} px", heights[0], heights[1]),
    );

    // Quit (Ctrl+Shift+Q) and start again: both windows come back where they were (§10.4).
    let before = [FIRST, SECOND].map(|title| {
        d.use_window(title, 10);
        d.geometry()
    });
    d.use_window(FIRST, 10);
    d.keys("ctrl+shift+q");
    let quit = d.wait_exit(20);
    d.check("K", "Quit closes both windows and the window ends", quit, "");
    if !quit || !d.start() {
        d.check("K", "the window opens again", false, "");
        return;
    }
    let both = d.use_window(FIRST, 30) && d.use_window(SECOND, 30);
    let after = [FIRST, SECOND].map(|title| {
        d.use_window(title, 10);
        d.geometry()
    });
    let near = |a: Option<(i32, i32, i32, i32)>, b: Option<(i32, i32, i32, i32)>| match (a, b) {
        (Some(a), Some(b)) => (a.0 - b.0).abs() < 40 && (a.2 - b.2).abs() < 40,
        _ => false,
    };
    d.check(
        "K",
        "after a restart both windows come back, where they were",
        both && near(before[0], after[0]) && near(before[1], after[1]),
        format!("before {before:?}, after {after:?}"),
    );
    d.use_window(SECOND, 10);
    let back = wait_for(60, || {
        let name = d.name_of("console.pane.header");
        name.contains("bash").then_some(name)
    });
    d.check(
        "K",
        "the restored second window shows the notebook",
        back.is_some(),
        format!("{back:?}"),
    );
    d.desktop.shot("k-3-restored", None);
}
