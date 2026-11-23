//! A GPUI window on a desktop of the build farm (spec §13.1: runtime evidence per platform;
//! `docs/infra/remote.md`, "Desktop builders"): the real window (`console-gui`), without a daemon,
//! opens and renders. On Linux (X11 under Xvfb, or a headless sway) the test finds the window,
//! saves a screenshot and checks that it shows more than one colour (GPUI rendered through Mesa's
//! software Vulkan), and reads the window's name through AT-SPI, as Orca and the Linux drivers
//! do. On Windows it waits for GPUI's log to name the GPU it renders on ("Using GPU: …"), which a
//! GPU builder must show as its NVIDIA adapter; the job's screenshots show the window.
//!
//! # Where it runs
//!
//! Only in a desktop run of the build farm, which names its desktop in `CONSOLE_DESKTOP` (`x11`,
//! `sway`, `windows`) and runs it as the farm's standard user; anywhere else it prints `SKIP` and
//! passes, so it never opens a window on a person's machine:
//!
//! ```text
//! xtask remote run --os linux-arm64 --desktop --wp M3-02 -- test -p console-gui --test linux_smoke -- --nocapture
//! xtask remote run --os linux-arm64 --desktop --sway --wp M3-02 -- test -p console-gui --test linux_smoke -- --nocapture
//! xtask remote run --os windows --desktop --gpu --wp M3-02 -- test -p console-gui --test linux_smoke -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The variable a desktop run of the build farm names its desktop in.
const DESKTOP_VAR: &str = "CONSOLE_DESKTOP";

/// The variable that names the run's screenshot directory (`screenshots/` of the results).
const SCREENSHOTS_VAR: &str = "CONSOLE_SCREENSHOTS";

/// The farm's standard users: `runner` on Linux builders, `console-runner` on Windows ones.
const FARM_USERS: &[&str] = &["runner", "console-runner"];

/// The title of Console's main window (`console_ui::WINDOW_TITLE`).
const WINDOW_TITLE: &str = "Console";

/// How long the window may take to appear, render, or show in the accessibility tree.
const PATIENCE: Duration = Duration::from_secs(60);

#[test]
fn a_gpui_window_opens_on_a_desktop_of_the_build_farm() {
    let Ok(desktop) = std::env::var(DESKTOP_VAR) else {
        eprintln!("SKIP: not in a desktop run of the build farm ({DESKTOP_VAR} is not set)");
        return;
    };
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    assert!(
        FARM_USERS.iter().any(|farm| user.eq_ignore_ascii_case(farm)),
        "refusing to open a window as {user:?}: this test runs only as the standard user of a \
         desktop builder of the build farm"
    );
    let shots = PathBuf::from(
        std::env::var_os(SCREENSHOTS_VAR).expect("a desktop run names its screenshot directory"),
    );
    let dir = tempfile::tempdir().expect("a temporary directory");
    let log = dir.path().join("gui.log");
    let window = Window::open(&log);
    match desktop.as_str() {
        "x11" | "sway" => linux(&desktop, &shots, &log),
        "windows" => windows(&log),
        other => panic!("{DESKTOP_VAR}={other}: not a desktop this test knows"),
    }
    print_gpu_lines(&log);
    drop(window);
}

/// The window's process, ended when the test ends (on every way out).
struct Window(Child);

impl Window {
    /// Starts the window (`console-gui`) without a daemon, on a channel of its own, logging to
    /// `log`.
    fn open(log: &Path) -> Window {
        let channel = format!("smoke-{}", std::process::id());
        let child = Command::new(env!("CARGO_BIN_EXE_console-gui"))
            .args(["--no-daemon", "--channel", &channel])
            .env("CONSOLE_GUI_LOG", log)
            .stdin(Stdio::null())
            .spawn()
            .expect("console-gui starts");
        Window(child)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// X11 or sway: the window shows on the display, renders, and is in the AT-SPI tree.
fn linux(desktop: &str, shots: &Path, log: &Path) {
    let found = wait_for(|| {
        if desktop == "x11" {
            succeeds(
                "xdotool",
                &["search", "--onlyvisible", "--name", &format!("^{WINDOW_TITLE}$")],
            )
        } else {
            output("swaymsg", &["-t", "get_tree", "-r"]).is_some_and(|tree| {
                let compact: String = tree.split_whitespace().collect();
                compact.contains(&format!("\"name\":\"{WINDOW_TITLE}\""))
            })
        }
    });
    assert!(found, "no {WINDOW_TITLE} window on the {desktop} display; GUI log:\n{}", read(log));
    println!("window: {WINDOW_TITLE} is on the {desktop} display");
    // Rendered: a screenshot of the whole display with more than a handful of colours (an
    // empty display, or a window GPUI could not draw into, has one or two).
    std::thread::sleep(Duration::from_secs(3));
    let shot = shots.join(format!("smoke-{desktop}.png"));
    let saved = if desktop == "x11" {
        succeeds("import", &["-window", "root", &format!("png:{}", shot.display())])
    } else {
        succeeds("grim", &[&shot.display().to_string()])
    };
    assert!(saved, "the screenshot {} could not be saved", shot.display());
    let colours = output("identify", &["-format", "%k", &shot.display().to_string()])
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    println!("screenshot: {} with {colours} colours", shot.display());
    assert!(colours > 8, "the window did not render ({colours} colours); GUI log:\n{}", read(log));
    // Read through AT-SPI: the window's name in the accessibility tree of the session.
    let mut names = Vec::new();
    let read_it = wait_for(|| {
        names = atspi_names();
        names.iter().any(|name| name == WINDOW_TITLE)
    });
    println!("AT-SPI: {names:?}");
    assert!(read_it, "no {WINDOW_TITLE} in the AT-SPI tree: {names:?}; GUI log:\n{}", read(log));
}

/// Windows: GPUI names the GPU it renders on; the job's screenshots show the window.
fn windows(log: &Path) {
    let named = wait_for(|| read(log).contains("Using GPU: "));
    assert!(named, "GPUI did not name its GPU; GUI log:\n{}", read(log));
    // Long enough for the job's screenshots (every 5 seconds) to show the window.
    std::thread::sleep(Duration::from_secs(12));
}

/// The names of the applications in the AT-SPI tree of this D-Bus session and of their
/// children (the windows), as `gdbus` reads them.
fn atspi_names() -> Vec<String> {
    let Some(address) = output(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.a11y.Bus",
            "--object-path",
            "/org/a11y/bus",
            "--method",
            "org.a11y.Bus.GetAddress",
        ],
    )
    .and_then(|text| quoted(&text).into_iter().next()) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let root = ("org.a11y.atspi.Registry".to_string(), "/org/a11y/atspi/accessible/root".into());
    for app in children(&address, &root) {
        names.extend(name(&address, &app));
        for child in children(&address, &app) {
            names.extend(name(&address, &child));
        }
    }
    names
}

/// The children of an accessible object: (bus name, object path) pairs.
fn children(address: &str, (bus, path): &(String, String)) -> Vec<(String, String)> {
    let Some(text) = output(
        "gdbus",
        &[
            "call",
            "--address",
            address,
            "--dest",
            bus,
            "--object-path",
            path,
            "--method",
            "org.a11y.atspi.Accessible.GetChildren",
        ],
    ) else {
        return Vec::new();
    };
    // `([(':1.17', objectpath '/org/a11y/atspi/accessible/root'), …],)`
    let parts = quoted(&text);
    parts.chunks_exact(2).map(|pair| (pair[0].clone(), pair[1].clone())).collect()
}

/// The name of an accessible object.
fn name(address: &str, (bus, path): &(String, String)) -> Option<String> {
    let text = output(
        "gdbus",
        &[
            "call",
            "--address",
            address,
            "--dest",
            bus,
            "--object-path",
            path,
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            "org.a11y.atspi.Accessible",
            "Name",
        ],
    )?;
    // `(<'Console'>,)`
    quoted(&text).into_iter().next()
}

/// The single-quoted strings of a `gdbus` answer, in order.
fn quoted(text: &str) -> Vec<String> {
    text.split('\'').skip(1).step_by(2).map(str::to_string).collect()
}

/// Polls `check` every half second until it holds or [`PATIENCE`] has passed.
fn wait_for(mut check: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if check() {
            return true;
        }
        if started.elapsed() > PATIENCE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether `program args` runs and exits with 0.
fn succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The standard output of `program args` when it exits with 0.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The GUI log so far (empty if there is none yet).
fn read(log: &Path) -> String {
    std::fs::read_to_string(log).unwrap_or_default()
}

/// The GUI log's lines about the GPU: which adapters GPUI found and which one it renders on.
fn print_gpu_lines(log: &Path) {
    for line in read(log).lines().filter(|line| line.contains("GPU") || line.contains("adapter")) {
        println!("gui log: {line}");
    }
}
