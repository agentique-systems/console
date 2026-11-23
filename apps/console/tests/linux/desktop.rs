//! The farm's Linux desktop (`docs/infra/remote.md`, "Desktop builders (Linux, `--desktop`)"):
//! an X server in memory (`CONSOLE_DESKTOP=x11`, display `:99`) or a headless sway
//! (`CONSOLE_DESKTOP=sway`). Keys and text go in through XTEST (`xdotool`) or the Wayland
//! virtual keyboard (`wtype`), clicks through XTEST; screenshots are ImageMagick's `import` or
//! `grim`, saved under `CONSOLE_SCREENSHOTS` (the run's `screenshots/`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// The variable a desktop run of the build farm names its desktop in.
const DESKTOP_VAR: &str = "CONSOLE_DESKTOP";
/// The variable that names the run's screenshot directory.
const SCREENSHOTS_VAR: &str = "CONSOLE_SCREENSHOTS";
/// The farm's standard user on Linux builders.
const FARM_USER: &str = "runner";

/// Which display server the desktop has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Xvfb: XTEST input, X selections, `import` screenshots.
    X11,
    /// A headless sway (Wayland): `wtype` keys, `grim` screenshots, no pointer device.
    Sway,
}

/// The desktop of this run.
pub(crate) struct Desktop {
    pub(crate) kind: Kind,
    shots: PathBuf,
    /// Sway: a virtual keyboard that lasts the whole run (`wtype` sleeping). The headless sway
    /// has no input device, and a seat without a keyboard gives no window the keyboard focus;
    /// each `wtype` call's own keyboard lives only while it types.
    keyboard: Option<Child>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if let Some(mut keyboard) = self.keyboard.take() {
            let _ = keyboard.kill();
            let _ = keyboard.wait();
        }
    }
}

impl Desktop {
    /// The desktop of the farm's desktop run, or `None` (with a `SKIP` line) anywhere else.
    /// Panics when the desktop is there but the user is not the farm's: this driver opens
    /// windows and sends input, which it never does on a person's machine.
    pub(crate) fn from_env() -> Option<Desktop> {
        let Ok(desktop) = std::env::var(DESKTOP_VAR) else {
            eprintln!(
                "SKIP: not in a Linux desktop run of the build farm ({DESKTOP_VAR} is not set)"
            );
            return None;
        };
        let kind = match desktop.as_str() {
            "x11" => Kind::X11,
            "sway" => Kind::Sway,
            other => panic!("{DESKTOP_VAR}={other}: not a Linux desktop this driver knows"),
        };
        let user = std::env::var("USER").unwrap_or_default();
        assert_eq!(
            user, FARM_USER,
            "refusing to drive a desktop as {user:?}: the scenarios open windows, take the focus and \
             send input; they run only as {FARM_USER} on a desktop builder of the build farm"
        );
        let shots = PathBuf::from(
            std::env::var_os(SCREENSHOTS_VAR)
                .expect("a desktop run names its screenshot directory"),
        );
        let keyboard = (kind == Kind::Sway)
            .then(|| {
                Command::new("wtype")
                    .args(["-s", "21600000"])
                    .stdin(Stdio::null())
                    .spawn()
                    .map_err(|error| eprintln!("wtype as the seat's keyboard: {error}"))
                    .ok()
            })
            .flatten();
        if keyboard.is_some() {
            // Let the seat announce its keyboard before a window starts.
            std::thread::sleep(Duration::from_millis(500));
        }
        Some(Desktop { kind, shots, keyboard })
    }

    /// Where named screenshots go.
    pub(crate) fn shots(&self) -> &Path {
        &self.shots
    }

    /// Types `text` into the focused window.
    pub(crate) fn type_text(&self, text: &str) {
        match self.kind {
            Kind::X11 => run("xdotool", &["type", "--delay", "15", "--", text]),
            Kind::Sway => {
                let mut args = WTYPE_WAKE.to_vec();
                args.extend(["-d", "15", "--", text]);
                run("wtype", &args);
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    /// Presses one chord in `xdotool` syntax (`ctrl+shift+n`, `alt+Left`, `Return`, `F6`).
    pub(crate) fn keys(&self, chord: &str) {
        match self.kind {
            Kind::X11 => run("xdotool", &["key", "--delay", "40", chord]),
            Kind::Sway => {
                let chord = wtype_chord(chord);
                let mut args = WTYPE_WAKE.to_vec();
                args.extend(chord.iter().map(String::as_str));
                run("wtype", &args);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    /// Presses the keys of `keysyms` down one after another, then releases them in reverse:
    /// `["ISO_Level3_Shift", "q"]` is AltGr+Q with the key itself, as a person presses it.
    pub(crate) fn hold(&self, keysyms: &[&str]) {
        match self.kind {
            Kind::X11 => {
                let mut args = vec!["keydown", "--delay", "40"];
                args.extend(keysyms);
                run("xdotool", &args);
                let mut args = vec!["keyup", "--delay", "40"];
                args.extend(keysyms.iter().rev());
                run("xdotool", &args);
            }
            Kind::Sway => {
                let mut args = WTYPE_WAKE.to_vec();
                for key in keysyms {
                    args.extend(["-P", *key]);
                }
                for key in keysyms.iter().rev() {
                    args.extend(["-p", *key]);
                }
                run("wtype", &args);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    /// A left click at a screen position (X11 only: sway has no pointer device here).
    pub(crate) fn click(&self, x: i32, y: i32) {
        self.button(x, y, "1");
    }

    /// A middle click at a screen position: PRIMARY's paste on Linux (spec §8.4).
    pub(crate) fn middle_click(&self, x: i32, y: i32) {
        self.button(x, y, "2");
    }

    fn button(&self, x: i32, y: i32, button: &str) {
        if self.kind != Kind::X11 {
            return;
        }
        point_at(x, y);
        std::thread::sleep(Duration::from_millis(100));
        run("xdotool", &["click", button]);
        std::thread::sleep(Duration::from_millis(400));
    }

    /// Selects text by dragging the left button from one screen position to another.
    pub(crate) fn drag(&self, from: (i32, i32), to: (i32, i32)) {
        if self.kind != Kind::X11 {
            return;
        }
        run("xdotool", &["mousemove", "--sync", &from.0.to_string(), &from.1.to_string()]);
        run("xdotool", &["mousedown", "1"]);
        std::thread::sleep(Duration::from_millis(100));
        run("xdotool", &["mousemove", "--sync", &to.0.to_string(), &to.1.to_string()]);
        std::thread::sleep(Duration::from_millis(100));
        run("xdotool", &["mouseup", "1"]);
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Turns the mouse wheel `notches` times at a screen position (down: towards the end).
    pub(crate) fn wheel(&self, x: i32, y: i32, down: bool, notches: u32) {
        if self.kind != Kind::X11 {
            return;
        }
        point_at(x, y);
        let button = if down { "5" } else { "4" };
        for _ in 0..notches {
            run("xdotool", &["click", button]);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Puts the pointer at a screen position (X11 only).
    pub(crate) fn point(&self, x: i32, y: i32) {
        if self.kind == Kind::X11 {
            point_at(x, y);
        }
    }

    /// One wheel notch where the pointer is (down: towards the end), and nothing else: what a
    /// probe times.
    pub(crate) fn wheel_here(&self, down: bool) {
        if self.kind == Kind::X11 {
            run("xdotool", &["click", if down { "5" } else { "4" }]);
        }
    }

    /// Turns the mouse wheel `notches` times at a screen position, `every_ms` apart, with one
    /// `xdotool` (down: towards the end): a steady scroll with no process started between the
    /// notches.
    pub(crate) fn wheel_burst(&self, x: i32, y: i32, down: bool, notches: u32, every_ms: u32) {
        if self.kind != Kind::X11 {
            return;
        }
        let button = if down { "5" } else { "4" };
        point_at(x, y);
        run(
            "xdotool",
            &["click", "--repeat", &notches.to_string(), "--delay", &every_ms.to_string(), button],
        );
    }

    /// Saves a screenshot named `name` of the X window `window`, or of the whole screen.
    pub(crate) fn shot(&self, name: &str, window: Option<u32>) -> bool {
        let path = self.shots.join(format!("{name}.png"));
        let saved = match (self.kind, window) {
            (Kind::X11, Some(window)) => succeeds(
                "import",
                &["-window", &window.to_string(), &format!("png:{}", path.display())],
            ),
            (Kind::X11, None) => {
                succeeds("import", &["-window", "root", &format!("png:{}", path.display())])
            }
            (Kind::Sway, _) => succeeds("grim", &[&path.display().to_string()]),
        };
        println!("shot {name}: {}", if saved { "saved" } else { "failed" });
        saved
    }

    /// The X keyboard layout with exactly the XKB options `options` (`setxkbmap -layout
    /// <layout> -option "" [-option <options>]`; none for an empty string); X11 only.
    pub(crate) fn layout_options(&self, layout: &str, options: &str) -> bool {
        if self.kind != Kind::X11 {
            return false;
        }
        let mut args = vec!["-layout", layout, "-option", ""];
        if !options.is_empty() {
            args.extend(["-option", options]);
        }
        succeeds("setxkbmap", &args)
    }

    /// The X keyboard layout (`setxkbmap -layout <layout> [-variant <variant>]`); X11 only.
    pub(crate) fn layout(&self, layout: &str, variant: Option<&str>) -> bool {
        if self.kind != Kind::X11 {
            return false;
        }
        let mut args = vec!["-layout", layout];
        if let Some(variant) = variant {
            args.extend(["-variant", variant]);
        }
        succeeds("setxkbmap", &args)
    }
}

/// What every `wtype` call starts with: each call is a virtual keyboard of its own, and the
/// window loses the first key that keyboard sends while it takes its keymap (seen as "cd"
/// arriving as "d"): a Shift tap, harmless if lost, between two pauses.
const WTYPE_WAKE: &[&str] = &["-s", "100", "-k", "Shift_L", "-s", "100"];

/// `wtype`'s arguments for a chord in `xdotool` syntax.
fn wtype_chord(chord: &str) -> Vec<String> {
    let parts: Vec<&str> = chord.split('+').collect();
    let (key, modifiers) = parts.split_last().expect("a chord has a key");
    let modifier = |name: &str| match name {
        "super" => "logo".to_owned(),
        other => other.to_owned(),
    };
    let mut args = Vec::new();
    for m in modifiers {
        args.extend(["-M".to_owned(), modifier(m)]);
    }
    args.extend(["-k".to_owned(), (*key).to_owned()]);
    for m in modifiers.iter().rev() {
        args.extend(["-m".to_owned(), modifier(m)]);
    }
    args
}

/// Moves the pointer to a screen position and waits until it is there, unless it is there
/// already (`xdotool mousemove --sync` to where the pointer is waits for a move that never
/// comes, about 15 s).
fn point_at(x: i32, y: i32) {
    let here = output("xdotool", &["getmouselocation", "--shell"]).is_some_and(|text| {
        let field = |name: &str| {
            text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<i32>().ok())
        };
        field("X=") == Some(x) && field("Y=") == Some(y)
    });
    if !here {
        run("xdotool", &["mousemove", "--sync", &x.to_string(), &y.to_string()]);
    }
}

/// Runs `program args` and waits; failures are printed, not fatal (a check sees the effect).
pub(crate) fn run(program: &str, args: &[&str]) {
    match Command::new(program).args(args).stdin(Stdio::null()).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "{program} {args:?}: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(error) => eprintln!("{program}: {error}"),
    }
}

/// Whether `program args` runs and exits with 0.
pub(crate) fn succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The standard output of `program args` when it exits with 0.
pub(crate) fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::wtype_chord;

    #[test]
    fn chords_become_wtype_arguments() {
        assert_eq!(wtype_chord("Return"), ["-k", "Return"]);
        assert_eq!(
            wtype_chord("ctrl+shift+n"),
            ["-M", "ctrl", "-M", "shift", "-k", "n", "-m", "shift", "-m", "ctrl"]
        );
    }
}
