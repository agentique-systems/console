//! The window as the Linux scenarios see it (the helpers of `tests/scenarios.ps1` and
//! `tests/workbench.ps1`, through AT-SPI): starting and closing `console`, its panes, cell
//! headers, outputs, live screens, the input editor's focus, keys, clicks, and screenshots.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::atspi::{Atspi, Node, Rect, Tree};
use super::checks::Checks;
use super::desktop::{Desktop, Kind, output};
use super::x11::X11;

/// What a run of the driver works with: the programs, the channel, the directories.
pub(crate) struct Setup {
    /// The window's executable, `console-gui` (beside `console`, ADR-117).
    pub(crate) exe: PathBuf,
    /// The channel of this run's daemon.
    pub(crate) channel: String,
    /// The daemon's data directory (`--data-dir`): a fresh install.
    pub(crate) data_dir: PathBuf,
    /// A scratch directory for the scenario's files (a git repository).
    pub(crate) repo: PathBuf,
    /// Where `results.json` and the logs go.
    pub(crate) out: PathBuf,
}

/// The clipboard question's grace time in these runs, in milliseconds (`--clipboard-grace-ms`;
/// the product's is 750): long enough that a click right after the question appears lands in it.
pub(crate) const CLIPBOARD_GRACE_MS: u64 = 3000;

/// A running `console` and its window.
struct Window {
    child: Child,
    pid: u32,
    /// The X window (X11 only).
    xid: Option<u32>,
    /// The application's bus name on the accessibility bus.
    app: String,
}

/// The driver: the desktop, the accessibility bus, the window, the checks.
pub(crate) struct Driver {
    pub(crate) desktop: Desktop,
    pub(crate) atspi: Atspi,
    pub(crate) checks: Checks,
    pub(crate) setup: Setup,
    window: Option<Window>,
    /// The window of the process the driver reads and acts on, by its title, when the process
    /// has several (Scenario K); `None`: the whole application.
    frame: Option<String>,
    launches: u32,
    /// Extra environment for the next `console` started (the input method of Spike I).
    pub(crate) env: Vec<(String, String)>,
}

/// A cell header: its cell ID and its accessible label (spec §8.5).
#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub(crate) cell: String,
    pub(crate) label: String,
}

impl Header {
    /// Whether the run is still queued or running (the label's status word).
    pub(crate) fn busy(&self) -> bool {
        self.label.split(", ").any(|part| part == "running" || part == "queued")
    }

    /// Whether the label carries the status word `status`.
    pub(crate) fn is(&self, status: &str) -> bool {
        self.label.split(", ").any(|part| part == status)
    }
}

/// A pane of the shown view.
#[derive(Debug, Clone)]
pub(crate) struct Pane {
    pub(crate) id: String,
    pub(crate) header: String,
    pub(crate) rect: Rect,
    path: String,
}

/// Polls `check` every 200 ms until it gives something or `seconds` passed.
pub(crate) fn wait_for<T>(seconds: u64, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Polls `check` until it holds or `seconds` passed.
pub(crate) fn wait_until(seconds: u64, mut check: impl FnMut() -> bool) -> bool {
    wait_for(seconds, || check().then_some(())).is_some()
}

/// Sleeps `ms` milliseconds.
pub(crate) fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// What `read` gives once two reads 300 ms apart agree (at most 5 s). A region's accessibility
/// text follows a change at most every 250 ms (`console_ui::terminal::A11Y_REFRESH_INTERVAL`),
/// so one read right after the output changed can be the text from before.
pub(crate) fn settled<T: PartialEq>(read: impl Fn() -> T) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = read();
    loop {
        pause(300);
        let next = read();
        if next == last || Instant::now() >= deadline {
            return next;
        }
        last = next;
    }
}

/// Whether `id` is a pane's id, `console.pane.<uuid>`.
fn pane_id(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("console.pane.")?;
    (rest.len() == 36 && rest.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(rest)
}

/// The cell of a header id, `console.cell.<cell>.header`.
fn header_cell(id: &str) -> Option<&str> {
    id.strip_prefix("console.cell.")?.strip_suffix(".header")
}

impl Driver {
    /// A driver on `desktop`, with nothing started yet.
    pub(crate) fn new(desktop: Desktop, setup: Setup) -> anyhow::Result<Driver> {
        std::fs::create_dir_all(setup.out.join("logs"))?;
        let atspi = Atspi::connect()?;
        let checks = Checks::new(&setup.out);
        Ok(Driver {
            desktop,
            atspi,
            checks,
            setup,
            window: None,
            frame: None,
            launches: 0,
            env: Vec::new(),
        })
    }

    /// A line of the log.
    pub(crate) fn log(&self, text: impl AsRef<str>) {
        self.checks.log(text);
    }

    /// Records a check; returns `ok`.
    pub(crate) fn check(
        &mut self,
        scenario: &str,
        what: &str,
        ok: bool,
        detail: impl AsRef<str>,
    ) -> bool {
        self.checks.check(scenario, what, ok, detail)
    }

    // ---- the window ---------------------------------------------------------------------

    /// Starts `console` on the run's channel and data directory and waits for its window and
    /// its accessibility tree. The daemon it starts is detached (spec §6.8) and outlives it.
    pub(crate) fn start(&mut self) -> bool {
        self.launches += 1;
        self.frame = None;
        let log = self.setup.out.join("logs").join(format!("console-gui-{}.log", self.launches));
        let stdio =
            self.setup.out.join("logs").join(format!("console-stdio-{}.log", self.launches));
        let file = File::create(&stdio).ok();
        let mut command = Command::new(&self.setup.exe);
        command
            .args(["--channel", &self.setup.channel])
            .arg("--data-dir")
            .arg(&self.setup.data_dir)
            .args(["--clipboard-grace-ms", &CLIPBOARD_GRACE_MS.to_string()])
            .env("CONSOLE_GUI_LOG", &log)
            .stdin(Stdio::null());
        for (name, value) in &self.env {
            command.env(name, value);
        }
        if let Some(file) = file {
            if let Ok(copy) = file.try_clone() {
                command.stdout(copy);
            }
            command.stderr(file);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.log(format!("console did not start: {error}"));
                return false;
            }
        };
        let pid = child.id();
        self.log(format!("console started, process {pid}"));
        let xid = match self.desktop.kind {
            Kind::X11 => wait_for(60, || find_x_window(pid)),
            Kind::Sway => None,
        };
        if self.desktop.kind == Kind::X11 && xid.is_none() {
            self.log("no X window of the process");
        }
        if let Some(xid) = xid {
            self.log(format!("X window {xid:#x}"));
        }
        let app = wait_for(60, || self.atspi.application_of(pid));
        let Some(app) = app else {
            self.log(format!(
                "the process is not on the accessibility bus; applications: {:?}",
                self.atspi.applications()
            ));
            self.window = Some(Window { child, pid, xid, app: String::new() });
            return false;
        };
        self.log(format!("accessibility: application {app}"));
        self.window = Some(Window { child, pid, xid, app });
        self.focus();
        let tree = wait_until(30, || self.by_id("console.status-bar").is_some());
        if !tree {
            let count = self.tree().map_or(0, |tree| tree.nodes.len());
            self.log(format!("no status bar in the accessibility tree ({count} objects)"));
        }
        tree
    }

    /// Finds the window's application on the accessibility bus again (after assistive
    /// technology was switched off and on it may have registered anew) and waits for its tree.
    pub(crate) fn refresh_app(&mut self) -> bool {
        let Some(pid) = self.pid() else { return false };
        let app = wait_for(60, || self.atspi.application_of(pid));
        if let (Some(window), Some(app)) = (self.window.as_mut(), app) {
            window.app = app;
        }
        wait_until(30, || self.by_id("console.status-bar").is_some())
    }

    /// The standard output and error of the window started last (`ZED_MEASUREMENTS` writes
    /// GPUI's frame durations there).
    pub(crate) fn stdio_log(&self) -> PathBuf {
        self.setup.out.join("logs").join(format!("console-stdio-{}.log", self.launches))
    }

    /// The process ID of the running `console`.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.window.as_ref().map(|window| window.pid)
    }

    /// The X window of the running `console`.
    pub(crate) fn xid(&self) -> Option<u32> {
        self.window.as_ref().and_then(|window| window.xid)
    }

    /// Asks the window to close (`WM_DELETE_WINDOW`; on sway the compositor's close) and
    /// waits up to 20 s for the process to end; true if it ended by itself. Otherwise it is
    /// killed: it is this driver's own child.
    pub(crate) fn close(&mut self) -> bool {
        let Some(mut window) = self.window.take() else { return true };
        if matches!(window.child.try_wait(), Ok(Some(_))) {
            return true;
        }
        match (self.desktop.kind, window.xid) {
            (Kind::X11, Some(xid)) => {
                if let Err(error) = X11::connect().and_then(|x| x.close(xid)) {
                    self.log(format!("close request: {error:#}"));
                }
            }
            _ => {
                let criteria = format!("[pid={}] kill", window.pid);
                super::desktop::run("swaymsg", &[&criteria]);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if matches!(window.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            pause(200);
        }
        // Why it did not end: is its window still there, is it still on the accessibility bus?
        let mapped = find_x_window(window.pid).is_some();
        let on_bus = self.atspi.application_of(window.pid).is_some();
        self.log(format!(
            "the process did not end within 20 s of the close request: window still shown: \
             {mapped}, still on the accessibility bus: {on_bus}"
        ));
        let _ = window.child.kill();
        let _ = window.child.wait();
        false
    }

    /// Gives the window the keyboard focus if it does not have it (X11: `XSetInputFocus`, as a
    /// window manager does without one here; sway: the compositor's focus).
    pub(crate) fn focus(&self) {
        let Some(window) = &self.window else { return };
        match (self.desktop.kind, window.xid) {
            (Kind::X11, Some(xid)) => {
                let focused = output("xdotool", &["getwindowfocus"])
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if focused != Some(xid) {
                    super::desktop::run("xdotool", &["windowfocus", &xid.to_string()]);
                    pause(100);
                }
            }
            (Kind::Sway, _) => {
                let criteria = format!("[pid={}] focus", window.pid);
                super::desktop::run("swaymsg", &[&criteria]);
            }
            _ => {}
        }
    }

    /// Moves the window to the top left corner of the screen and gives it this size (X11: there
    /// is no window manager, so the window is configured directly, as a person resizing it
    /// would), then waits for the window to lay itself out.
    pub(crate) fn resize(&self, width: u32, height: u32) {
        let Some(xid) = self.xid() else { return };
        let xid = xid.to_string();
        super::desktop::run("xdotool", &["windowmove", &xid, "0", "0"]);
        super::desktop::run(
            "xdotool",
            &["windowsize", &xid, &width.to_string(), &height.to_string()],
        );
        pause(1500);
    }

    /// The window's position on the screen.
    fn origin(&self) -> (i32, i32) {
        let Some(xid) = self.xid() else { return (0, 0) };
        let Some(text) = output("xdotool", &["getwindowgeometry", "--shell", &xid.to_string()])
        else {
            return (0, 0);
        };
        let value = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('=')?.trim().parse().ok())
                .unwrap_or(0)
        };
        (value("X"), value("Y"))
    }

    /// The window's own log and stdio, and the daemon's and hosts' logs, for a failure.
    pub(crate) fn dump_logs(&self) {
        if let Some(status) = self.by_id("console.status-bar.daemon") {
            println!("daemon status: {}", status.name);
        }
        let mut files = Vec::new();
        collect_logs(&self.setup.out.join("logs"), &mut files);
        collect_logs(&self.setup.data_dir, &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            let tail = &lines[lines.len().saturating_sub(60)..];
            println!("---- {} ({} bytes)", file.display(), text.len());
            for line in tail {
                println!("{line}");
            }
        }
    }

    // ---- reading ------------------------------------------------------------------------

    fn app(&self) -> Option<&str> {
        self.window.as_ref().map(|window| window.app.as_str()).filter(|app| !app.is_empty())
    }

    /// A reading of the window's whole tree (of the window [`Self::use_window`] chose, when the
    /// process has several).
    pub(crate) fn tree(&self) -> Option<Tree> {
        let tree = self.atspi.tree(self.app()?).ok()?;
        match &self.frame {
            Some(title) => tree.window(title),
            None => Some(tree),
        }
    }

    /// From now on the driver reads, types into, clicks, and shoots the window of the process
    /// titled `title` (`Console`, `Console (2)`, …), once it is mapped; false when it is not
    /// there within `seconds`.
    pub(crate) fn use_window(&mut self, title: &str, seconds: u64) -> bool {
        let Some(pid) = self.pid() else { return false };
        let xid = match self.desktop.kind {
            Kind::X11 => match wait_for(seconds, || find_x_window_titled(pid, title)) {
                Some(xid) => Some(xid),
                None => {
                    self.log(format!("no X window titled {title:?} of process {pid}"));
                    return false;
                }
            },
            Kind::Sway => None,
        };
        if let Some(window) = self.window.as_mut() {
            window.xid = xid;
        }
        self.frame = Some(title.to_owned());
        // As a person turns to a window: it gets the keyboard.
        self.focus();
        wait_until(seconds, || self.by_id("console.status-bar").is_some())
    }

    /// Moves the window to `x`, `y` on the screen and gives it this size (X11: configured
    /// directly, there is no window manager), then waits for it to lay itself out.
    pub(crate) fn place(&self, x: i32, y: i32, width: u32, height: u32) {
        let Some(xid) = self.xid() else { return };
        let xid = xid.to_string();
        super::desktop::run("xdotool", &["windowmove", &xid, &x.to_string(), &y.to_string()]);
        super::desktop::run(
            "xdotool",
            &["windowsize", &xid, &width.to_string(), &height.to_string()],
        );
        pause(1500);
    }

    /// The window's position and size on the screen (X11).
    pub(crate) fn geometry(&self) -> Option<(i32, i32, i32, i32)> {
        let xid = self.xid()?;
        let text = output("xdotool", &["getwindowgeometry", "--shell", &xid.to_string()])?;
        let value = |name: &str| -> Option<i32> {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('=')?.trim().parse().ok())
        };
        Some((value("X")?, value("Y")?, value("WIDTH")?, value("HEIGHT")?))
    }

    /// Waits up to `seconds` for the process to end by itself (after *Quit*); true if it did.
    pub(crate) fn wait_exit(&mut self, seconds: u64) -> bool {
        let Some(window) = self.window.as_mut() else { return true };
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if matches!(window.child.try_wait(), Ok(Some(_))) {
                self.window = None;
                return true;
            }
            pause(200);
        }
        false
    }

    /// The first object whose id is `id`.
    pub(crate) fn by_id(&self, id: &str) -> Option<Node> {
        self.tree()?.by_id(id).cloned()
    }

    /// The name of the first object whose id is `id`, or "".
    pub(crate) fn name_of(&self, id: &str) -> String {
        self.by_id(id).map(|node| node.name).unwrap_or_default()
    }

    /// The text of an object (its Text interface).
    pub(crate) fn text(&self, node: &Node) -> Option<String> {
        self.atspi.text(self.app()?, &node.path)
    }

    /// The rectangle of an object, in window coordinates.
    pub(crate) fn rect(&self, node: &Node) -> Option<Rect> {
        self.atspi.extents(self.app()?, &node.path)
    }

    /// Performs an object's default action (AT-SPI `DoAction(0)`).
    pub(crate) fn invoke(&self, node: &Node) -> Option<bool> {
        self.atspi.do_action(self.app()?, &node.path, 0)
    }

    /// The caret offset and the selection of a text object.
    pub(crate) fn caret(&self, node: &Node) -> (Option<i32>, Option<(i32, i32)>) {
        let Some(app) = self.app() else { return (None, None) };
        (self.atspi.caret(app, &node.path), self.atspi.selection(app, &node.path))
    }

    /// The panes of the shown view, left to right, then top to bottom.
    pub(crate) fn panes(&self) -> Vec<Pane> {
        let Some(tree) = self.tree() else { return Vec::new() };
        let mut panes: Vec<Pane> = tree
            .nodes
            .iter()
            .filter_map(|node| {
                let id = pane_id(&node.id)?;
                let header = tree.within(node, "console.pane.header").map(|h| h.name.clone());
                Some(Pane {
                    id: id.to_owned(),
                    header: header.unwrap_or_default(),
                    rect: self.rect(node).unwrap_or_default(),
                    path: node.path.clone(),
                })
            })
            .collect();
        panes.sort_by_key(|pane| (pane.rect.x, pane.rect.y));
        panes
    }

    /// The pane with id `id`.
    pub(crate) fn pane(&self, id: &str) -> Option<Pane> {
        self.panes().into_iter().find(|pane| pane.id == id)
    }

    /// The ids of the shown panes.
    pub(crate) fn pane_ids(&self) -> Vec<String> {
        self.panes().into_iter().map(|pane| pane.id).collect()
    }

    /// The pane's headers in one string, for details.
    pub(crate) fn pane_headers(&self) -> String {
        self.panes().iter().map(|pane| pane.header.as_str()).collect::<Vec<_>>().join(" | ")
    }

    /// The first object with id `id` inside the pane `pane` (or the whole window).
    pub(crate) fn within(&self, pane: Option<&str>, id: &str) -> Option<Node> {
        let tree = self.tree()?;
        match pane {
            None => tree.by_id(id).cloned(),
            Some(pane) => {
                let root = tree.by_id(&format!("console.pane.{pane}"))?;
                tree.within(root, id).cloned()
            }
        }
    }

    /// Every object inside the pane (or the window) whose id satisfies `matches`.
    pub(crate) fn matching(&self, pane: Option<&str>, matches: impl Fn(&str) -> bool) -> Vec<Node> {
        let Some(tree) = self.tree() else { return Vec::new() };
        match pane {
            None => tree.matching(matches).into_iter().cloned().collect(),
            Some(pane) => match tree.by_id(&format!("console.pane.{pane}")) {
                Some(root) => tree.matching_within(root, matches).into_iter().cloned().collect(),
                None => Vec::new(),
            },
        }
    }

    /// The cell headers of a pane (or of the window), in document order.
    pub(crate) fn headers(&self, pane: Option<&str>) -> Vec<Header> {
        self.matching(pane, |id| header_cell(id).is_some())
            .into_iter()
            .filter_map(|node| {
                Some(Header { cell: header_cell(&node.id)?.to_owned(), label: node.name })
            })
            .collect()
    }

    /// The last header whose label quotes `command` exactly.
    pub(crate) fn header_of(&self, pane: Option<&str>, command: &str) -> Option<Header> {
        let quoted = format!("command: \"{command}\"");
        self.headers(pane).into_iter().rev().find(|h| h.label.contains(&quoted))
    }

    /// The text of a cell's first output region.
    pub(crate) fn output_of(&self, pane: Option<&str>, cell: &str) -> Option<String> {
        let node = self.within(pane, &format!("console.cell.{cell}.output.0"))?;
        self.text(&node)
    }

    /// [`Self::output_of`] once it has stopped changing ([`settled`]): for a single read right
    /// after the output changed.
    pub(crate) fn output_settled(&self, pane: Option<&str>, cell: &str) -> Option<String> {
        settled(|| self.output_of(pane, cell))
    }

    /// [`Self::outputs_of`] once it has stopped changing ([`settled`]).
    pub(crate) fn outputs_settled(&self, pane: Option<&str>, cell: &str) -> String {
        settled(|| self.outputs_of(pane, cell))
    }

    /// The text of every output region of a cell, joined by line breaks.
    pub(crate) fn outputs_of(&self, pane: Option<&str>, cell: &str) -> String {
        let prefix = format!("console.cell.{cell}.output.");
        self.matching(pane, |id| id.starts_with(&prefix))
            .iter()
            .filter_map(|node| self.text(node))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every output region of the window: its cell and its text.
    pub(crate) fn all_outputs(&self) -> Vec<(String, String)> {
        self.matching(None, |id| id.starts_with("console.cell.") && id.contains(".output."))
            .iter()
            .filter_map(|node| {
                let cell = node.id.strip_prefix("console.cell.")?.split(".output.").next()?;
                Some((cell.to_owned(), self.text(node)?))
            })
            .collect()
    }

    /// The live screens of a pane (or of the window).
    pub(crate) fn live_screens(&self, pane: Option<&str>) -> Vec<Node> {
        self.matching(pane, |id| id.starts_with("console.run.") && id.ends_with(".screen"))
    }

    /// The text of the first live screen of a pane (or of the window).
    pub(crate) fn live_text(&self, pane: Option<&str>) -> Option<String> {
        let screen = self.live_screens(pane).into_iter().next()?;
        self.text(&screen)
    }

    /// Whether the input editor of a pane (or the window's first) has the keyboard focus.
    pub(crate) fn editor_focused(&self, pane: Option<&str>) -> bool {
        self.within(pane, "console.input-editor").is_some_and(|editor| editor.focused())
    }

    /// The text of the input editor of a pane (or the window's first).
    pub(crate) fn editor_text(&self, pane: Option<&str>) -> Option<String> {
        let editor = self.within(pane, "console.input-editor")?;
        self.text(&editor)
    }

    /// The id of the object with the keyboard focus.
    pub(crate) fn focused_id(&self) -> String {
        self.tree().and_then(|tree| tree.focused().map(|node| node.id.clone())).unwrap_or_default()
    }

    // ---- acting -------------------------------------------------------------------------

    /// Types `text` into the window.
    pub(crate) fn type_text(&self, text: &str) {
        self.focus();
        self.desktop.type_text(text);
    }

    /// Presses a chord (`xdotool` syntax).
    pub(crate) fn keys(&self, chord: &str) {
        self.focus();
        self.desktop.keys(chord);
    }

    /// The screen position of a point of an object: its centre, at most 20 px below its top.
    pub(crate) fn point_of(&self, node: &Node) -> Option<(i32, i32)> {
        let rect = self.rect(node)?;
        let (x, y) = self.origin();
        Some((x + rect.x + rect.width / 2, y + rect.y + (rect.height / 2).min(20)))
    }

    /// Clicks an object (its centre, at most 20 px below its top).
    pub(crate) fn click(&self, node: &Node) -> bool {
        let Some((x, y)) = self.point_of(node) else { return false };
        self.focus();
        self.desktop.click(x, y);
        true
    }

    /// Clicks the first object with id `id`, once it is there.
    pub(crate) fn click_id(&self, id: &str, seconds: u64) -> bool {
        match wait_for(seconds, || self.by_id(id)) {
            Some(node) => self.click(&node),
            None => {
                self.log(format!("no element {id}"));
                false
            }
        }
    }

    /// The screen position of a window point.
    pub(crate) fn screen_point(&self, x: i32, y: i32) -> (i32, i32) {
        let (ox, oy) = self.origin();
        (ox + x, oy + y)
    }

    /// Saves a screenshot of the window named `name`.
    pub(crate) fn shot(&self, name: &str) {
        self.desktop.shot(name, self.xid());
    }

    // ---- composite steps ----------------------------------------------------------------

    /// Types `command` into the pane's editor and presses Enter; waits until its cell is
    /// finished and returns its header.
    pub(crate) fn run_in(&self, pane: Option<&str>, command: &str, seconds: u64) -> Option<Header> {
        wait_until(15, || self.editor_focused(pane));
        self.type_text(command);
        self.keys("Return");
        wait_for(seconds, || self.header_of(pane, command).filter(|h| !h.busy()))
    }

    /// Runs `command` and returns the first line of its output that contains `needle`.
    pub(crate) fn say(&self, pane: Option<&str>, command: &str, needle: &str) -> Option<String> {
        let header = self.run_in(pane, command, 60)?;
        wait_for(20, || {
            let text = self.output_of(pane, &header.cell)?;
            text.lines().find(|line| line.contains(needle)).map(str::to_owned)
        })
    }

    /// Clicks the pane's input editor; true once it has the keyboard.
    pub(crate) fn focus_editor(&self, pane: &str) -> bool {
        if let Some(editor) = self.within(Some(pane), "console.input-editor") {
            self.click(&editor);
        }
        wait_until(10, || self.editor_focused(Some(pane)))
    }

    /// Clicks the pane's live screen, which gives the running program the keyboard.
    pub(crate) fn focus_live(&self, pane: &str) -> bool {
        match self.live_screens(Some(pane)).into_iter().next() {
            Some(screen) => self.click(&screen),
            None => false,
        }
    }

    /// The pane that is not one of `known`, once its kernel is up (its header names `shell`).
    pub(crate) fn wait_new_pane(&self, known: &[&str], shell: &str, seconds: u64) -> Option<Pane> {
        wait_for(seconds, || {
            self.panes().into_iter().find(|pane| {
                !known.contains(&pane.id.as_str())
                    && pane.header.contains(shell)
                    && !starting(&pane.header)
            })
        })
    }

    /// In the open "New notebook" dialog: the arrow keys to the profile whose name contains
    /// `name`, then Enter.
    pub(crate) fn choose_profile(&self, name: &str) -> bool {
        let buttons = self.matching(None, |id| id.starts_with("console.dialog.profile."));
        let Some(index) = buttons.iter().position(|button| button.name.contains(name)) else {
            let names: Vec<&str> = buttons.iter().map(|b| b.name.as_str()).collect();
            self.log(format!("no profile matches {name}: {names:?}"));
            return false;
        };
        for _ in 0..index {
            self.keys("Right");
        }
        self.keys("Return");
        true
    }

    /// The text of the status bar's kernel count.
    pub(crate) fn kernels_text(&self) -> String {
        self.name_of("console.status-bar.kernels")
    }

    /// The id of the sidebar's view named `name`.
    pub(crate) fn view_named(&self, name: &str) -> Option<String> {
        self.matching(None, |id| {
            id.strip_prefix("console.sidebar.view.").is_some_and(|rest| !rest.contains('.'))
        })
        .into_iter()
        .find(|node| node.name == name || node.name == format!("{name}, shown"))
        .map(|node| node.id["console.sidebar.view.".len()..].to_owned())
    }

    /// Ends the run: writes `results.json`, dumps the logs if anything failed, closes the
    /// window; returns the number of failed checks.
    pub(crate) fn finish(&mut self) -> usize {
        let failed = self.checks.failed();
        if failed > 0 {
            self.dump_logs();
        }
        self.close();
        self.checks.finish()
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(mut window) = self.window.take() {
            let _ = window.child.kill();
            let _ = window.child.wait();
        }
    }
}

/// Whether a pane header says its kernel is not up (yet or any more).
pub(crate) fn starting(header: &str) -> bool {
    ["starting", "failed", "ending", "ended", "lost"].iter().any(|word| header.contains(word))
}

/// The visible top-level X window named "Console" of process `pid`.
fn find_x_window(pid: u32) -> Option<u32> {
    find_x_window_titled(pid, "Console")
}

/// The visible top-level X window of process `pid` titled exactly `title`.
fn find_x_window_titled(pid: u32, title: &str) -> Option<u32> {
    let pattern = format!("^{}$", regex_quoted(title));
    // `--all`: of the process *and* so named (xdotool's default is either, which is any window
    // of the process once it has two).
    let text = output(
        "xdotool",
        &["search", "--all", "--onlyvisible", "--pid", &pid.to_string(), "--name", &pattern],
    )
    .or_else(|| output("xdotool", &["search", "--onlyvisible", "--name", &pattern]))?;
    text.lines().filter_map(|line| line.trim().parse().ok()).next_back()
}

/// `text` as a regular expression that matches it literally (`xdotool search --name`).
fn regex_quoted(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let special = "\\^$.|?*+()[]{}".contains(c);
            special.then_some('\\').into_iter().chain(std::iter::once(c))
        })
        .collect()
}

fn collect_logs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_logs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "log" || ext == "txt") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Header, header_cell, pane_id};

    #[test]
    fn ids_and_labels_are_read_like_the_windows_driver_reads_them() {
        assert_eq!(
            pane_id("console.pane.0123abcd-0123-4567-89ab-0123456789ab"),
            Some("0123abcd-0123-4567-89ab-0123456789ab")
        );
        assert_eq!(pane_id("console.pane.header"), None);
        assert_eq!(header_cell("console.cell.c1.header"), Some("c1"));
        let header = Header { cell: "c".into(), label: "run 2, command: \"x\", running".into() };
        assert!(header.busy());
        let header =
            Header { cell: "c".into(), label: "run 2, command: \"running\", succeeded".into() };
        assert!(!header.busy() && header.is("succeeded"));
    }
}
