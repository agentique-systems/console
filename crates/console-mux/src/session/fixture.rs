//! Test fixture of the session tests (WP M1-17): a program that does not obey the graceful end
//! at once. It is not part of the product and is never shipped.
//!
//! ```text
//! mux-session-fixture stubborn [HOLD_MS] [LIFE_MS]
//! ```
//!
//! prints `ready`, and then does nothing for `LIFE_MS` (default 8 s, at most 10 s) and exits
//! with code 0. When it is told to end gracefully (the pseudoconsole is closed, or a hang-up
//! arrives) it keeps running for another `HOLD_MS` (default 3 s, at most 4 s, which is within
//! what Windows grants a console program) and then exits with code 1.
//!
//! **Bounded by construction:** there is no loop, both times have a hard maximum, and the
//! process ends by itself whatever happens. A test that needs it gone earlier ends it through
//! the session that started it.
//!
//! It has no code that depends on the operating system: the graceful end reaches it through
//! `console_platform::control`, as `CTRL_CLOSE_EVENT` on Windows and `SIGHUP` elsewhere.

use std::io::Write;
use std::time::Duration;

use console_platform::control::{ControlEvent, ControlHandler};

/// The longest the graceful end is put off. Windows ends a console program five seconds after
/// the close event whatever it does.
const MAX_HOLD: Duration = Duration::from_secs(4);

/// The longest the program lives.
const MAX_LIFE: Duration = Duration::from_secs(10);

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("stubborn") {
        eprintln!("usage: mux-session-fixture stubborn [HOLD_MS] [LIFE_MS]");
        std::process::exit(2);
    }
    let millis = |arg: Option<String>, default: u64, most: Duration| {
        let asked = arg.and_then(|text| text.parse().ok()).unwrap_or(default);
        Duration::from_millis(asked).min(most)
    };
    let hold = millis(args.next(), 3000, MAX_HOLD);
    let life = millis(args.next(), 8000, MAX_LIFE);

    let handler = ControlHandler::install(move |event| {
        if matches!(event, ControlEvent::Close | ControlEvent::Terminate) {
            // Not yet: the request is obeyed after `hold`. (On Windows the process would be
            // ended as soon as this callback returned.)
            std::thread::sleep(hold);
            std::process::exit(1);
        }
    });
    if handler.is_err() {
        eprintln!("mux-session-fixture: cannot handle control events");
        std::process::exit(3);
    }
    println!("ready");
    let _ = std::io::stdout().flush();
    std::thread::sleep(life);
}
