//! M1-09's desktop check (spec §3.3, §3.5, §5.5, §8.3–§8.5): Console's input editor and a live
//! cell's key capture, driven on a real Windows desktop like Spike I.
//!
//! One binary, two modes:
//!
//! ```text
//! input_drive app   --log <file> [--focus editor|live] [--exit-after <s>]
//! input_drive drive [--out <dir>] [--only <case>,<case>...]
//! ```
//!
//! * `app` opens one window with [`console_ui::editor::InputEditor`] and
//!   [`console_ui::keys::LiveInput`], owned by a scripted stand-in for the notebook and the
//!   daemon (fixed history and completions). Every event the components emit is written to
//!   `--log`, one JSON object per line.
//! * `drive` starts the app once per case, switches its keyboard layout or input method, types
//!   with `SendInput`, takes screenshots, reads the log, the system caret, and UI Automation,
//!   and writes `results.json`, the logs, and the screenshots (also as base64 JSON, which
//!   `remote run` brings back) to `--out` (default `target/criterion/m1-09`).
//!
//! # Where it runs
//!
//! Both modes open a window, take the focus, send input, and capture the screen. They refuse to
//! start unless the user is `console-runner`, the standard user of the disposable EC2 desktop
//! builders (`docs/infra/remote.md`); they never run on a developer's machine
//! (`docs/progress/wp/COMMON.md`, "The machine is in use by a person").

#[cfg(windows)]
#[path = "input_drive/app.rs"]
mod app;
#[cfg(windows)]
#[path = "input_drive/driver.rs"]
mod driver;
#[cfg(windows)]
#[path = "text_input/journal.rs"]
mod journal;
#[cfg(windows)]
#[allow(dead_code)] // Shared with Spike I's driver, which uses more of it.
#[path = "text_input/screen.rs"]
mod screen;
#[cfg(windows)]
#[allow(dead_code)] // As above.
#[path = "text_input/uia.rs"]
mod uia;

/// The only account the driver runs under: the standard user of the EC2 desktop builders.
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
            "input_drive: refusing to run as {user:?}: it opens windows, takes the focus, and \
             sends input; it runs only as {DESKTOP_USER} on an EC2 desktop builder"
        );
        std::process::exit(2);
    }
    let result = match mode.as_str() {
        "app" => app::parse_args(&rest).and_then(app::run),
        "drive" => driver::parse_args(&rest).and_then(driver::run),
        _ => Err("usage: input_drive app --log <file> ... | input_drive drive ...".into()),
    };
    if let Err(error) = result {
        eprintln!("input_drive: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("input_drive: runs on a Windows desktop only");
    std::process::exit(2);
}

/// The thread's keyboard layout as a KLID string (`00000407` for German).
#[cfg(windows)]
fn layout_id() -> String {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW;
    let mut name = [0u16; 9];
    // SAFETY: the buffer has the documented size (KL_NAMELENGTH).
    match unsafe { GetKeyboardLayoutNameW(&mut name) } {
        Ok(()) => String::from_utf16_lossy(&name[..8]),
        Err(error) => format!("error: {error}"),
    }
}

/// A short name of a key: `Char(q)`, `Named(KeypadEnter)`, `F13`.
#[cfg(windows)]
fn key_name(key: console_domain::input::Key) -> String {
    use console_domain::input::Key;
    match key {
        Key::Char(c) => format!("Char({c})"),
        Key::Named(named) => format!("Named({named:?})"),
        Key::Function(number) => format!("F{number}"),
    }
}

/// A C-2.0 key event as JSON (field names as in `common.proto`).
#[cfg(windows)]
fn key_event_json(event: &console_domain::input::KeyEvent) -> serde_json::Value {
    use console_domain::input::{KeyAction, Modifiers};
    let names: Vec<&str> = [
        (Modifiers::SHIFT_LEFT, "ShiftLeft"),
        (Modifiers::SHIFT_RIGHT, "ShiftRight"),
        (Modifiers::CTRL_LEFT, "CtrlLeft"),
        (Modifiers::CTRL_RIGHT, "CtrlRight"),
        (Modifiers::ALT_LEFT, "AltLeft"),
        (Modifiers::ALT_RIGHT, "AltRight"),
        (Modifiers::SUPER_LEFT, "SuperLeft"),
        (Modifiers::SUPER_RIGHT, "SuperRight"),
        (Modifiers::ALT_GRAPH, "AltGr"),
        (Modifiers::CAPS_LOCK, "CapsLock"),
        (Modifiers::NUM_LOCK, "NumLock"),
    ]
    .into_iter()
    .filter(|(bit, _)| event.modifiers.contains(*bit))
    .map(|(_, name)| name)
    .collect();
    serde_json::json!({
        "key": key_name(event.key),
        "action": match event.action {
            KeyAction::Press => "PRESS",
            KeyAction::Repeat => "REPEAT",
            KeyAction::Release => "RELEASE",
        },
        "modifiers": event.modifiers.bits(),
        "modifier_names": names,
        "text": event.text,
        "physical": event.physical.map(|usage| format!("0x{usage:02X}")),
    })
}
