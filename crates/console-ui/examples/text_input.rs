//! Spike I (spec §19.2, D-10): text input and accessibility on the pinned GPUI, measured on a
//! real Windows desktop.
//!
//! One binary, two modes:
//!
//! ```text
//! text_input app   --log <file> [--focus editor|live] [--announce-ms <ms>] [--exit-after <s>]
//!                  [--system-caret on|off]
//! text_input drive [--out <dir>] [--only <case>,<case>...]
//! ```
//!
//! The driver writes to `target/criterion/spike-i` by default: `remote run` brings back JSON
//! files from `target/criterion`, so screenshots are also written there as base64 JSON.
//!
//! * `app` opens one window with an **input editor** (spec §3.3: GPUI's input-handler path, with
//!   marked text and `bounds_for_range` for the input method's candidate window) and a **live
//!   cell** (spec §3.5, §5.5: every key becomes a `KeyEvent` with key, action, modifier sides,
//!   AltGr, physical key, and text; a composition commits as one text input). Every GPUI event,
//!   every input-handler call, and every event the live cell would send is written to `--log`
//!   as one JSON object per line. A polite live region announces the live cell's output,
//!   rate-limited (spec §8.5).
//! * `drive` starts the app once per case, switches the app's keyboard layout and input method,
//!   types with `SendInput` (scan codes, so the layout applies), takes screenshots during
//!   composition, reads the app's log, and checks UI Automation from its own process. It writes
//!   the evidence to `--out` and prints one `CASE` line per case.
//!
//! # Where it runs
//!
//! Both modes open a window, take the focus, send input, and capture the screen. They refuse to
//! start unless the user is `console-runner`, the standard user of the disposable EC2 desktop
//! builders (`docs/infra/remote.md`); they never run on a developer's machine
//! (`docs/progress/wp/COMMON.md`, "The machine is in use by a person").

#[cfg(windows)]
#[path = "text_input/app.rs"]
mod app;
#[cfg(windows)]
#[path = "text_input/driver.rs"]
mod driver;
#[cfg(windows)]
#[path = "text_input/journal.rs"]
mod journal;
#[cfg(windows)]
#[path = "text_input/keys.rs"]
mod keys;
#[cfg(windows)]
#[path = "text_input/screen.rs"]
mod screen;
#[cfg(windows)]
#[path = "text_input/uia.rs"]
mod uia;

/// The only account the spike runs under: the standard user of the EC2 desktop builders.
#[cfg(windows)]
const DESKTOP_USER: &str = "console-runner";

#[cfg(windows)]
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let user = std::env::var("USERNAME").unwrap_or_default();
    if !user.eq_ignore_ascii_case(DESKTOP_USER) {
        eprintln!(
            "text_input: refusing to run as {user:?}: Spike I opens windows, takes the focus, and \
             sends input; it runs only as {DESKTOP_USER} on an EC2 desktop builder"
        );
        std::process::exit(2);
    }
    let result = match mode.as_str() {
        "app" => app::parse_args(&rest).and_then(app::run),
        "drive" => driver::parse_args(&rest).and_then(driver::run),
        _ => {
            Err("usage: text_input app --log <file> ... | text_input drive --out <dir> ...".into())
        }
    };
    if let Err(error) = result {
        eprintln!("text_input: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("text_input: Spike I runs on a Windows desktop only");
    std::process::exit(2);
}
