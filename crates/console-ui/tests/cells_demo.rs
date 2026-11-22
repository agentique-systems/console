//! The one real-window check of the cell chrome (spec §8.5).
//!
//! The headless tests cannot see the accessibility tree: the test platform builds none (see
//! `root_view.rs`). This file holds a demo view with the header of every run status, a
//! collapsed-lines notice and the headings of two system cells, and one test that shows it in a
//! real window and reads it the way a screen reader does: through UI Automation, from another
//! process.
//!
//! # The machine is in use by a person
//!
//! The real run is **off unless asked for** (`docs/progress/wp/COMMON.md`), and runs on an EC2
//! desktop builder, never on a developer's own machine:
//!
//! ```text
//! cargo xtask remote run --os windows --gpui --desktop -- nextest run -p console-ui --test cells_demo --no-capture
//! ```
//!
//! with `CONSOLE_CELLS_DEMO=1` set for the run.
//!
//! * The window opens **without the keyboard focus** (`SW_SHOWNOACTIVATE`), and nothing here
//!   ever activates the application or a window, moves the mouse or sends input.
//! * The window opens only on a display that is **not the primary one**.
//!   `CONSOLE_CELLS_DEMO_DISPLAY=N` picks the N-th display; if that is the primary display,
//!   or there is no second display, the run is skipped and says so.
//! * Nothing is captured: the probe reads the UI Automation tree of this process's own window.
//! * The probe script runs under the execution policy of the machine, with no policy switch.
//!   If the policy refuses the script, or PowerShell may not start, the run prints `SKIP` with
//!   the reason and tries nothing else (STATUS F-53).
//! * The window is closed as soon as the tree was read, or after 40 seconds at the latest.
//!
//! Without the variable the test prints `SKIP` and passes; the demo view itself is still
//! tested headless below.

use console_document_view::{ViewConfig, collapsed_lines};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{CellId, KernelSessionId, RunId};
use console_domain::output::OutputSize;
use console_domain::run::{Run, RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_ui::cell::{
    CellAction, CellTheme, CommandHeaderModel, Notice, NoticeModel, accessible_label, action_id,
    cell_notice, collapsed_notice, collapsed_notice_id, command_header, header_content, header_id,
    notice_content, notice_id,
};
use gpui::{
    Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, prelude::*,
};

/// Title of the demo window; the probe finds the window by it.
#[cfg(windows)]
const WINDOW_TITLE: &str = "cells_demo";

/// A fixed cell id, so that the accessibility ids of a run are the same every time.
fn cell(n: u8) -> CellId {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70; // UUID version 7
    bytes[8] = 0x80; // RFC 4122 variant
    bytes[15] = n;
    CellId::from_bytes(&bytes).expect("a well-formed UUIDv7")
}

/// The header states of spec §3.4: queued, running, succeeded, failed, interrupted, exit
/// unknown, and an unverified run (Prompt level, spec §4.9) in WSL that is collapsed.
fn demo_models() -> Vec<CommandHeaderModel> {
    let start = 1_700_000_000_000;
    let base = |n: u8, text: &str, number: u64, status: RunStatus| {
        let cell = cell(n);
        CommandHeaderModel {
            cell,
            text: text.to_owned(),
            run: Some(Run {
                id: RunId::new(),
                cell,
                kernel_session: KernelSessionId::new(),
                execution_number: Some(number),
                submitted_text: text.to_owned(),
                origin: RunOrigin::User,
                verified: true,
                status,
                started_at: Some(Timestamp(start)),
                ended_at: (status != RunStatus::Running).then_some(Timestamp(start + 12_000)),
                cwd_before: None,
                cwd_after: None,
                output: OutputSize {
                    lines: 40,
                    bytes: 400,
                    longest_line_cells: 30,
                    ..OutputSize::default()
                },
                interactive: false,
                type_ahead_discarded: 0,
                marks: Default::default(),
            }),
            earlier_runs: 0,
            exec_env: ExecEnv::Host,
            now: Timestamp(start + 12_400),
            collapsed: false,
            can_run: true,
        }
    };

    let mut queued = base(1, "cargo doc", 0, RunStatus::Queued);
    if let Some(run) = queued.run.as_mut() {
        *run =
            Run::queued(run.id, run.cell, run.kernel_session, "cargo doc".into(), RunOrigin::User)
                .expect("a valid queued run");
    }

    let running = base(2, "cargo build --workspace", 1, RunStatus::Running);

    let mut succeeded = base(3, "cargo test", 2, RunStatus::Succeeded);
    if let Some(run) = succeeded.run.as_mut() {
        run.cwd_before = Some(EnvPath::Host("C:\\src\\console".into()));
    }

    let mut failed = base(4, "cargo clippy -- -D warnings", 3, RunStatus::Failed(101));
    if let Some(run) = failed.run.as_mut() {
        run.ended_at = Some(Timestamp(start + 185_000));
    }
    failed.earlier_runs = 2;

    let interrupted = base(5, "ping -t localhost", 4, RunStatus::Interrupted);

    // cmd.exe (spec §3.4, §4.2): exit status unknown.
    let unknown = base(6, "dir", 5, RunStatus::Unknown);

    let mut unverified = base(7, "make -j8 all", 6, RunStatus::Succeeded);
    if let Some(run) = unverified.run.as_mut() {
        run.verified = false;
        run.cwd_before =
            Some(EnvPath::Wsl { distro: "Ubuntu".to_owned(), path: "/home/u/app".to_owned() });
        run.output.lines = 12_000;
    }
    unverified.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
    unverified.collapsed = true;

    vec![queued, running, succeeded, failed, interrupted, unknown, unverified]
}

/// The headings of two system cells (spec §2.3, §4.4 item 7).
fn demo_notices() -> Vec<NoticeModel> {
    vec![
        NoticeModel { cell: cell(8), notice: Notice::StartupOutput, lines: 12, collapsed: true },
        NoticeModel { cell: cell(9), notice: Notice::KernelRestarted, lines: 0, collapsed: false },
    ]
}

/// The demo: the headers, the notice of the collapsed one, and two system cell headings.
struct DemoView {
    models: Vec<CommandHeaderModel>,
    notices: Vec<NoticeModel>,
    theme: CellTheme,
}

impl DemoView {
    fn new() -> Self {
        Self { models: demo_models(), notices: demo_notices(), theme: CellTheme::dark() }
    }
}

impl Render for DemoView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // The demo performs nothing: the chrome only emits.
        let mut column = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(self.theme.background)
            .text_color(self.theme.text);
        for model in &self.models {
            column = column.child(command_header(model, &self.theme, |_, _, _, _| {}));
            let config = ViewConfig::default();
            let preview = model
                .collapsed
                .then(|| {
                    collapsed_lines(
                        model.output_lines(),
                        config.collapse_after_lines,
                        config.collapse_head_lines,
                        config.collapse_tail_lines,
                    )
                })
                .flatten();
            if let Some((head, tail)) = preview {
                column = column.child(collapsed_notice(
                    model.cell,
                    tail.start - head.end,
                    &self.theme,
                    |_, _, _, _| {},
                ));
            }
        }
        for notice in &self.notices {
            column = column.child(cell_notice(notice, &self.theme, |_, _, _, _| {}));
        }
        column
    }
}

/// A node the demo must publish: UI Automation id, control type, parent, whether it takes the
/// keyboard focus, and name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpectedNode {
    id: String,
    control_type: &'static str,
    parent: String,
    focusable: bool,
    name: String,
}

/// Parent id of the nodes directly below the window.
const WINDOW_PARENT: &str = "<window>";

/// Every node the demo must publish, from the same functions the elements use.
fn expected_nodes() -> Vec<ExpectedNode> {
    let mut nodes = Vec::new();
    for model in demo_models() {
        let content = header_content(&model);
        let header = header_id(model.cell);
        nodes.push(ExpectedNode {
            id: header.clone(),
            control_type: "ControlType.Group",
            parent: WINDOW_PARENT.to_owned(),
            focusable: true,
            name: accessible_label(&model),
        });
        for action in &content.actions {
            nodes.push(ExpectedNode {
                id: action_id(model.cell, *action),
                control_type: "ControlType.Button",
                parent: header.clone(),
                focusable: true,
                name: action.label(model.collapsed).to_owned(),
            });
        }
        if model.collapsed {
            nodes.push(ExpectedNode {
                id: collapsed_notice_id(model.cell),
                control_type: "ControlType.Button",
                parent: WINDOW_PARENT.to_owned(),
                focusable: true,
                name: "11,900 lines hidden, show all lines".to_owned(),
            });
        }
    }
    for notice in demo_notices() {
        let content = notice_content(&notice);
        let heading = notice_id(notice.cell);
        nodes.push(ExpectedNode {
            id: heading.clone(),
            control_type: "ControlType.Group",
            parent: WINDOW_PARENT.to_owned(),
            focusable: true,
            name: content.label,
        });
        if content.collapsible {
            nodes.push(ExpectedNode {
                id: action_id(notice.cell, CellAction::ToggleCollapse),
                control_type: "ControlType.Button",
                parent: heading,
                focusable: true,
                name: CellAction::ToggleCollapse.label(notice.collapsed).to_owned(),
            });
        }
    }
    nodes
}

// --- always: the demo itself, headless ----------------------------------------------------------

#[test]
fn the_demo_shows_every_header_state() {
    let labels: Vec<String> = demo_models().iter().map(accessible_label).collect();
    assert_eq!(
        labels,
        [
            "queued, command: \"cargo doc\"",
            "run 1, running, 12 seconds, command: \"cargo build --workspace\"",
            "run 2, succeeded, 12 seconds, directory: \"C:\\src\\console\", command: \"cargo test\"",
            "run 3, failed, exit code 101, 3 minutes 5 seconds, 2 earlier runs, \
             command: \"cargo clippy -- -D warnings\"",
            "run 4, interrupted, 12 seconds, command: \"ping -t localhost\"",
            "run 5, exit unknown, 12 seconds, command: \"dir\"",
            "run 6, succeeded, 12 seconds, WSL Ubuntu, unverified, output collapsed, 12,000 lines, \
             directory: \"/home/u/app\", command: \"make -j8 all\"",
        ]
    );

    let nodes = expected_nodes();
    let ids: std::collections::BTreeSet<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
    assert_eq!(ids.len(), nodes.len(), "every accessibility id is unique in the window");
    // 7 headers; actions: queued 1, running 3, finished 3 × 5; 1 notice; 2 headings, 1 toggle.
    assert_eq!(nodes.len(), 7 + (1 + 3 + 15) + 1 + 2 + 1);
    assert!(nodes.iter().all(|node| !node.name.is_empty()), "every node has a name");
}

#[gpui::test]
fn the_demo_view_paints_every_cell_headless(cx: &mut TestAppContext) {
    let window = cx.add_window(|_window, _cx| DemoView::new());
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();

    // Every expected node is an element of its own, and the test window (as large as the
    // test platform) has room for all of them.
    let viewport = cx.update(|window, _| window.viewport_size());
    for node in expected_nodes() {
        let selector: &'static str = Box::leak(node.id.clone().into_boxed_str());
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{} not painted", node.id));
        assert!(bounds.size.width > gpui::px(0.) && bounds.size.height > gpui::px(0.));
        assert!(bounds.bottom() <= viewport.height, "{} is below the window", node.id);
    }
}

/// The demo never activates the application or a window: that would take the focus from
/// whoever is using the machine. (The two needles are split so that this test does not find
/// itself.)
#[test]
fn the_demo_never_activates_anything() {
    let source = include_str!("cells_demo.rs");
    for call in [["cx.acti", "vate("].concat(), [".activate_", "window("].concat()] {
        assert!(!source.contains(&call), "the demo calls {call}");
    }
    assert!(source.contains("focus: false"), "the window is opened without the focus");
}

// --- on request: the real window, read from outside --------------------------------------------

/// Off unless `CONSOLE_CELLS_DEMO=1`; see the top of this file.
#[test]
fn the_cell_chrome_is_readable_through_ui_automation() {
    if std::env::var("CONSOLE_CELLS_DEMO").as_deref() != Ok("1") {
        eprintln!("SKIP: the real-window check runs only with CONSOLE_CELLS_DEMO=1");
        return;
    }
    real_window::run();
}

/// UI Automation is the Windows accessibility API; the probe is a PowerShell script. On other
/// platforms there is nothing to run yet (AT-SPI and NSAccessibility probes are pending CI).
#[cfg(not(windows))]
mod real_window {
    pub(super) fn run() {
        eprintln!("SKIP: the UI Automation probe exists only on Windows");
    }
}

#[cfg(windows)]
mod real_window {
    use std::cell::RefCell;
    use std::os::windows::process::CommandExt as _;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gpui::{
        App, AppContext as _, Bounds, DisplayId, TitlebarOptions, WindowBounds, WindowOptions, px,
        size,
    };

    use super::{DemoView, ExpectedNode, WINDOW_PARENT, WINDOW_TITLE, expected_nodes};

    /// `CREATE_NO_WINDOW`: the probe's console must not appear on the user's screen.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// How long the probe may take before the window is closed without a result.
    const PROBE_DEADLINE: Duration = Duration::from_secs(40);

    /// Reads the UI Automation tree of the demo window from another process and writes one
    /// line per node. It only reads: it sends no input and sets no focus.
    const PROBE_SCRIPT: &str = r#"param(
  [Parameter(Mandatory = $true)] [int] $ProcessId,
  [Parameter(Mandatory = $true)] [string] $Title,
  [Parameter(Mandatory = $true)] [int] $Count,
  [Parameter(Mandatory = $true)] [string] $Out,
  [int] $TimeoutSeconds = 30
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -Namespace CellsDemoProbe -Name Native -MemberDefinition @'
[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
'@
$AE = [System.Windows.Automation.AutomationElement]
$lines = New-Object System.Collections.Generic.List[string]

function Find-DemoWindow {
  $byProcess = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $ProcessId)
  foreach ($candidate in $AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $byProcess)) {
    if ($candidate.Current.Name -eq $Title) { return $candidate }
  }
  return $null
}

function Walk($element, $parentId, $out) {
  $walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
  $child = $walker.GetFirstChild($element)
  while ($null -ne $child) {
    $c = $child.Current
    $name = (($c.Name -replace "`r", '') -replace "`n", '\n') -replace "`t", ' '
    [void]$out.Add(("NODE`t{0}`t{1}`t{2}`t{3}`t{4}" -f $c.AutomationId, $c.ControlType.ProgrammaticName, $parentId, $c.IsKeyboardFocusable, $name))
    Walk $child $c.AutomationId $out
    $child = $walker.GetNextSibling($child)
  }
}

$window = $null
$deadline = (Get-Date).AddSeconds($TimeoutSeconds)
while ($null -eq $window -and (Get-Date) -lt $deadline) {
  Start-Sleep -Milliseconds 200
  $window = Find-DemoWindow
}
if ($null -eq $window) {
  [void]$lines.Add("ERROR`tno window titled '$Title' in process $ProcessId")
} else {
  # The first query activates AccessKit in the app; GPUI then draws a frame and publishes the
  # tree, so poll until the cell nodes are there.
  $nodes = New-Object System.Collections.Generic.List[string]
  do {
    $nodes.Clear()
    Walk $window '<window>' $nodes
    $found = @($nodes | Where-Object { $_ -like "NODE`tconsole.cell.*" }).Count
    if ($found -lt $Count) { Start-Sleep -Milliseconds 250 }
  } while ($found -lt $Count -and (Get-Date) -lt $deadline)
  $w = $window.Current
  $r = $w.BoundingRectangle
  $foreground = ([CellsDemoProbe.Native]::GetForegroundWindow() -eq [IntPtr]$w.NativeWindowHandle)
  [void]$lines.Add(("WINDOW`t{0}`t{1}`t{2},{3},{4},{5}`t{6}" -f $w.Name, $w.ControlType.ProgrammaticName, [int]$r.X, [int]$r.Y, [int]$r.Width, [int]$r.Height, $foreground))
  $lines.AddRange($nodes)
}
[System.IO.File]::WriteAllLines($Out, $lines, (New-Object System.Text.UTF8Encoding($false)))
"#;

    /// What the real run found.
    enum Outcome {
        /// The run could not be done without disturbing the user, and why.
        Skipped(String),
        /// The lines the probe wrote, or why it wrote none.
        Probed(Result<Vec<String>, ProbeError>),
    }

    /// Why the probe wrote no lines.
    #[derive(Debug)]
    enum ProbeError {
        /// The machine did not let the probe script run: its execution policy refused the
        /// file, or PowerShell was not allowed to start. The owner's answer, not a failure of
        /// the demo; nothing else is tried.
        Refused(String),
        /// Anything else: the check failed.
        Failed(String),
    }

    /// Where a PowerShell that was started with a policy switch keeps that policy for its
    /// children (the process scope). The tool that runs the tests is often such a PowerShell;
    /// a probe that inherited the variable would run under that tool's policy, not the
    /// machine's.
    const PROCESS_SCOPE_POLICY: &str = "PSExecutionPolicyPreference";

    /// The reason, when PowerShell did not run the script file because the execution policy of
    /// the machine refused it: what PowerShell wrote, on one line.
    ///
    /// A refusal is known by the help topic and the link that PowerShell names in each of its
    /// policy messages, translated or not, wherever the console width breaks the text.
    /// Anything else that PowerShell reports is not a refusal and stays a failure.
    fn policy_refusal(said: &str) -> Option<String> {
        let unbroken: String = said.chars().filter(|c| !c.is_whitespace()).collect();
        if !(unbroken.contains("about_Execution_Policies") || unbroken.contains("LinkID=135170")) {
            return None;
        }
        let message = said.split_whitespace().collect::<Vec<_>>().join(" ");
        Some(message.chars().take(400).collect())
    }

    /// The display to open the window on: never the primary one. `requested` is an index into
    /// `displays`; without it the first display that is not the primary one is used.
    pub(super) fn choose_display<Id: Copy + PartialEq>(
        requested: Option<usize>,
        displays: &[Id],
        primary: Option<Id>,
    ) -> Result<Id, String> {
        let display = match requested {
            Some(index) => displays
                .get(index)
                .copied()
                .ok_or_else(|| format!("display {index} does not exist"))?,
            None => displays
                .iter()
                .copied()
                .find(|display| Some(*display) != primary)
                .ok_or_else(|| "there is no second display".to_owned())?,
        };
        if Some(display) == primary {
            return Err("the requested display is the primary display".to_owned());
        }
        Ok(display)
    }

    /// The options of the demo window: on `display`, and without the keyboard focus.
    fn window_options(display: DisplayId, cx: &App) -> WindowOptions {
        let content = size(px(1000.), px(760.));
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                Some(display),
                content,
                cx,
            ))),
            display_id: Some(display),
            titlebar: Some(TitlebarOptions {
                title: Some(WINDOW_TITLE.into()),
                ..Default::default()
            }),
            focus: false,
            ..WindowOptions::default()
        }
    }

    /// The files of one probe run, in the temporary directory and named after this process.
    struct ProbeFiles {
        /// The probe script.
        script: PathBuf,
        /// What the probe read.
        out: PathBuf,
        /// What PowerShell said when it could not run the script.
        errors: PathBuf,
    }

    /// Runs the probe script against this process and returns the lines it wrote.
    fn probe(count: usize) -> Result<Vec<String>, ProbeError> {
        let pid = std::process::id();
        let dir = std::env::temp_dir();
        let files = ProbeFiles {
            script: dir.join(format!("console-cells-demo-{pid}.ps1")),
            out: dir.join(format!("console-cells-demo-{pid}.txt")),
            errors: dir.join(format!("console-cells-demo-{pid}.err")),
        };
        let result = run_probe(&files, pid, count);
        // Best effort: the files are small and named after this process.
        let _ = std::fs::remove_file(&files.script);
        let _ = std::fs::remove_file(&files.out);
        let _ = std::fs::remove_file(&files.errors);
        result
    }

    fn run_probe(files: &ProbeFiles, pid: u32, count: usize) -> Result<Vec<String>, ProbeError> {
        let failed =
            |what: &str, error: std::io::Error| ProbeError::Failed(format!("{what}: {error}"));
        std::fs::write(&files.script, PROBE_SCRIPT)
            .map_err(|error| failed("write script", error))?;
        let errors = std::fs::File::create(&files.errors)
            .map_err(|error| failed("create the error file", error))?;
        let output = errors.try_clone().map_err(|error| failed("share the error file", error))?;
        // No policy switch, and no policy inherited from the tool that runs the test: the
        // script file runs under the execution policy of the machine (STATUS F-53). What
        // PowerShell says about a refusal (on either stream; the probe itself prints nothing)
        // goes to a file, so that it can be told from a failure of the probe.
        let spawned = Command::new("powershell.exe")
            .env_remove(PROCESS_SCOPE_POLICY)
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&files.script)
            .args(["-ProcessId", &pid.to_string(), "-Title", super::WINDOW_TITLE])
            .args(["-Count", &count.to_string(), "-Out"])
            .arg(&files.out)
            .stdin(Stdio::null())
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            // Security software answers a refused start with "Access is denied".
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(ProbeError::Refused(format!(
                    "powershell.exe was not started: {error}"
                )));
            }
            Err(error) => return Err(failed("start powershell.exe", error)),
        };

        let started = Instant::now();
        let status = loop {
            match child.try_wait().map_err(|error| failed("wait for the probe", error))? {
                Some(status) => break status,
                None if started.elapsed() > PROBE_DEADLINE => {
                    // Stop what was started (CLAUDE.md): the probe must not outlive the test.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ProbeError::Failed("the probe did not finish in time".to_owned()));
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        if !status.success() {
            // The file is in the console's code page; the marks of a refusal are ASCII.
            let said = std::fs::read(&files.errors).unwrap_or_default();
            if let Some(reason) = policy_refusal(&String::from_utf8_lossy(&said)) {
                return Err(ProbeError::Refused(reason));
            }
        }
        let text = std::fs::read_to_string(&files.out)
            .map_err(|error| failed(&format!("the probe ({status}) wrote no result"), error))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    pub(super) fn run() {
        let requested = std::env::var("CONSOLE_CELLS_DEMO_DISPLAY")
            .ok()
            .map(|value| value.parse::<usize>().expect("CONSOLE_CELLS_DEMO_DISPLAY is an index"));
        let expected = expected_nodes();
        let count = expected.len();

        let outcome: Rc<RefCell<Option<Outcome>>> = Rc::default();
        let sink = Rc::clone(&outcome);
        gpui_platform::application().run(move |cx: &mut App| {
            let displays: Vec<DisplayId> =
                cx.displays().iter().map(|display| display.id()).collect();
            let primary = cx.primary_display().map(|display| display.id());
            let display = match choose_display(requested, &displays, primary) {
                Ok(display) => display,
                Err(reason) => {
                    *sink.borrow_mut() = Some(Outcome::Skipped(reason));
                    cx.quit();
                    return;
                }
            };
            let options = window_options(display, cx);
            if let Err(error) = cx.open_window(options, |_, cx| cx.new(|_| DemoView::new())) {
                let reason = ProbeError::Failed(format!("cannot open a window: {error}"));
                *sink.borrow_mut() = Some(Outcome::Probed(Err(reason)));
                cx.quit();
                return;
            }
            // The application is never activated: the window stays in the background.
            let probing = cx.background_executor().spawn(async move { probe(count) });
            cx.spawn(async move |cx| {
                let result = probing.await;
                *sink.borrow_mut() = Some(Outcome::Probed(result));
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        match outcome.take() {
            None => panic!("the application quit before the probe finished"),
            Some(Outcome::Skipped(reason)) => {
                eprintln!("SKIP: no window was opened: {reason}");
            }
            Some(Outcome::Probed(Err(ProbeError::Refused(reason)))) => {
                eprintln!("SKIP: the machine did not let the probe script run: {reason}");
            }
            Some(Outcome::Probed(Err(ProbeError::Failed(error)))) => {
                panic!("the probe failed: {error}")
            }
            Some(Outcome::Probed(Ok(lines))) => {
                for line in &lines {
                    println!("UIA {line}");
                }
                let failures = check(&lines, &expected);
                assert!(failures.is_empty(), "UI Automation tree: {failures:#?}");
                println!("PASS: {count} cell nodes read through UI Automation");
            }
        }
    }

    /// Compares what the probe read with what the demo must publish.
    pub(super) fn check(lines: &[String], expected: &[ExpectedNode]) -> Vec<String> {
        let mut failures = Vec::new();
        let fields: Vec<Vec<&str>> = lines.iter().map(|line| line.split('\t').collect()).collect();

        for error in fields.iter().filter(|fields| fields[0] == "ERROR") {
            failures.push(format!("probe: {}", error.get(1).copied().unwrap_or_default()));
        }
        match fields.iter().find(|fields| fields[0] == "WINDOW") {
            None => failures.push("no window was read".to_owned()),
            Some(window) => {
                if window.get(1).copied() != Some(WINDOW_TITLE) {
                    failures.push(format!("window name is {:?}", window.get(1)));
                }
                if window.get(4).copied() != Some("False") {
                    failures.push("the demo window was the foreground window".to_owned());
                }
            }
        }

        for node in expected {
            let name = node.name.replace('\n', "\\n");
            let focusable = if node.focusable { "True" } else { "False" };
            let want = ["NODE", &node.id, node.control_type, &node.parent, focusable, &name];
            match fields.iter().find(|fields| fields.get(1).copied() == Some(node.id.as_str())) {
                None => failures.push(format!("no element with AutomationId {}", node.id)),
                Some(found) if found.as_slice() != want.as_slice() => {
                    failures.push(format!("{}: read {found:?}, expected {want:?}", node.id));
                }
                Some(_) => {}
            }
        }
        // Nothing of a cell is published that the demo does not expect: the parts of a header
        // are plain text, not nodes, so nothing is announced twice.
        for found in fields.iter().filter(|fields| fields[0] == "NODE") {
            let id = found.get(1).copied().unwrap_or_default();
            if id.starts_with("console.cell.") && !expected.iter().any(|node| node.id == id) {
                failures.push(format!("unexpected element {found:?}"));
            }
        }
        if expected.iter().all(|node| node.parent != WINDOW_PARENT) {
            failures.push("the expectation has no top-level node".to_owned());
        }
        failures
    }

    #[test]
    fn the_window_never_opens_on_the_primary_display() {
        // Two displays, 7 is the primary one.
        assert_eq!(choose_display(None, &[7, 9], Some(7)), Ok(9));
        assert_eq!(choose_display(None, &[9, 7], Some(7)), Ok(9));
        assert_eq!(choose_display(Some(1), &[7, 9], Some(7)), Ok(9));
        // The primary display is refused even when asked for.
        assert!(choose_display(Some(0), &[7, 9], Some(7)).is_err());
        // One display, or none: there is nowhere to open the window.
        assert!(choose_display(None, &[7], Some(7)).is_err());
        assert!(choose_display(Some(0), &[7], Some(7)).is_err());
        assert!(choose_display::<u32>(None, &[], None).is_err());
        assert!(choose_display(Some(5), &[7, 9], Some(7)).is_err());
    }

    /// STATUS F-53: a script that the machine's execution policy refuses is a `SKIP` with
    /// PowerShell's own words; a probe that ran and failed stays a failure.
    #[test]
    fn a_refused_probe_script_is_told_from_a_failed_probe() {
        // Windows PowerShell 5.1 under `Restricted`, as it breaks the text at the console width.
        let restricted = "File C:\\Temp\\console-cells-demo-1.ps1 cannot be loaded because running scripts \
                          is disabled on this\r\nsystem. For more information, see \
                          about_Execution_Pol\r\nicies at https:/go.microsoft.com/fwlink/?LinkID=135170.\r\n    \
                          + FullyQualifiedErrorId : UnauthorizedAccess\r\n";
        let reason = policy_refusal(restricted).expect("a refusal");
        assert!(
            reason.starts_with(
                "File C:\\Temp\\console-cells-demo-1.ps1 cannot be loaded because running scripts \
                 is disabled on this system."
            ),
            "{reason}"
        );
        assert!(!reason.contains('\n') && reason.chars().count() <= 400);
        let unsigned = "File C:\\Temp\\p.ps1 cannot be loaded. The file C:\\Temp\\p.ps1 is not digitally \
                        signed. See about_Execution_Policies at \
                        https://go.microsoft.com/fwlink/?LinkID=135170.";
        assert!(policy_refusal(unsigned).is_some());

        // The probe's own failures are not refusals.
        for failure in [
            "",
            "Exception calling \"FindAll\" with \"2\" argument(s): \"Access is denied.\"",
            "Add-Type : Cannot add type. Compilation errors occurred.",
        ] {
            assert_eq!(policy_refusal(failure), None, "{failure}");
        }
    }

    #[test]
    fn the_check_accepts_the_expected_tree_and_nothing_else() {
        let expected = expected_nodes();
        let mut lines =
            vec!["WINDOW\tcells_demo\tControlType.Window\t-1460,160,1000,760\tFalse".to_owned()];
        lines.push("NODE\t\tControlType.TitleBar\t<window>\tFalse\t".to_owned());
        for node in &expected {
            lines.push(format!(
                "NODE\t{}\t{}\t{}\t{}\t{}",
                node.id,
                node.control_type,
                node.parent,
                if node.focusable { "True" } else { "False" },
                node.name.replace('\n', "\\n"),
            ));
        }
        assert_eq!(check(&lines, &expected), Vec::<String>::new());

        // A wrong name, a missing node, an extra cell node and a focused window are found.
        let mut wrong = lines.clone();
        // The first node is the header of the queued run.
        assert!(wrong[2].contains("queued, command"), "{}", wrong[2]);
        wrong[2] = wrong[2].replace("queued", "succeeded");
        assert_eq!(check(&wrong, &expected).len(), 1);

        let mut missing = lines.clone();
        missing.remove(3);
        assert_eq!(check(&missing, &expected).len(), 1);

        let mut extra = lines.clone();
        extra.push(
            "NODE\tconsole.cell.x.header.status\tControlType.Text\t<window>\tFalse\tok".into(),
        );
        assert_eq!(check(&extra, &expected).len(), 1);

        let mut focused = lines.clone();
        focused[0] = focused[0].replace("\tFalse", "\tTrue");
        assert_eq!(check(&focused, &expected), ["the demo window was the foreground window"]);

        assert_eq!(check(&[], &expected).len(), 1 + expected.len());
    }
}
