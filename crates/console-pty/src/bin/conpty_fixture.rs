//! Test fixture for the ConPTY measurements (WP M0-04; spec §14.3 Spike E part 1).
//!
//! A console program that writes exact bytes to its console and reports the console events it
//! receives, so that no shell influences what is measured. Every report is a line of the form
//! `<<NAME detail>>`. It is driven entirely by its arguments:
//!
//! | Command | Behaviour |
//! |---|---|
//! | `info [VAR…]` | print console modes, code pages, size, cwd, and the named variables |
//! | `write HEX…` | write each hex-decoded argument with one `WriteFile` call, then exit |
//! | `lines N CHUNK` | N text lines, each wrapped in an OSC 133 pair; CHUNK bytes per write (0 = one write per line) |
//! | `flood MIB CHUNK_KIB` | MIB mebibytes of plain text, then `<<FLOOD-END>>` |
//! | `watch [--raw] [--event-file P] [--close-delay-ms N]` | report key, resize, and control events until `q` |
//! | `spam [--event-file P]` | write text forever, even when writes fail |
//! | `spawn-child` | start a grandchild (`idle`), report its pid, sleep forever |
//! | `idle` | never touch the console; sleep forever |
//! | `exit CODE` | exit with CODE |
//!
//! It never ships with Console.

#[cfg(not(windows))]
fn main() {
    eprintln!("conpty-fixture only does something on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(fixture::run());
}

#[cfg(windows)]
mod fixture {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::os::windows::io::FromRawHandle;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
        ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT, FOCUS_EVENT, GetConsoleCP,
        GetConsoleMode, GetConsoleOutputCP, GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD,
        KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
        SetConsoleMode, SetConsoleOutputCP, WINDOW_BUFFER_SIZE_EVENT,
    };
    use windows::core::BOOL;

    /// Usage error.
    const EXIT_USAGE: i32 = 64;
    /// A console call failed.
    const EXIT_CONSOLE: i32 = 90;

    const CP_UTF8: u32 = 65001;

    /// Where control events are logged, for tests that cannot rely on console output.
    static EVENT_FILE: OnceLock<PathBuf> = OnceLock::new();
    /// How long the handler sits on `CTRL_CLOSE_EVENT` before returning.
    static CLOSE_DELAY_MS: AtomicU64 = AtomicU64::new(0);

    /// The process's standard output, written with plain `WriteFile` so that the console
    /// receives exactly the bytes given (Rust's `Stdout` would re-encode them as UTF-16).
    struct Out {
        handle: HANDLE,
        file: ManuallyDrop<File>,
    }

    impl Out {
        fn open() -> Option<Out> {
            // SAFETY: GetStdHandle has no preconditions.
            let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.ok()?;
            if handle.is_invalid() || handle.0.is_null() {
                return None;
            }
            // SAFETY: the handle is the process's open standard output. ManuallyDrop keeps the
            // File from closing a handle this program does not own.
            let file = ManuallyDrop::new(unsafe { File::from_raw_handle(handle.0) });
            Some(Out { handle, file })
        }

        fn write(&self, bytes: &[u8]) -> bool {
            (&*self.file).write_all(bytes).is_ok()
        }

        fn line(&self, text: &str) -> bool {
            self.write(format!("{text}\r\n").as_bytes())
        }

        /// Console window size in character cells.
        fn size(&self) -> Option<(i32, i32)> {
            let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
            // SAFETY: the handle is open and `info` is a valid out-pointer.
            unsafe { GetConsoleScreenBufferInfo(self.handle, &mut info) }.ok()?;
            let window = info.srWindow;
            Some((
                i32::from(window.Right) - i32::from(window.Left) + 1,
                i32::from(window.Bottom) - i32::from(window.Top) + 1,
            ))
        }

        fn mode(&self) -> Option<u32> {
            console_mode(self.handle)
        }

        /// What a VT-emitting program does first: UTF-8 output and VT processing.
        fn enable_vt(&self) -> bool {
            let Some(mode) = self.mode() else { return false };
            let mode = CONSOLE_MODE(mode) | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            // SAFETY: the handle is open; the calls have no other preconditions.
            unsafe {
                SetConsoleMode(self.handle, mode).is_ok() && SetConsoleOutputCP(CP_UTF8).is_ok()
            }
        }
    }

    fn console_mode(handle: HANDLE) -> Option<u32> {
        let mut mode = CONSOLE_MODE(0);
        // SAFETY: `mode` is a valid out-pointer; an invalid handle makes the call fail.
        unsafe { GetConsoleMode(handle, &mut mode) }.ok()?;
        Some(mode.0)
    }

    fn stdin_handle() -> Option<HANDLE> {
        // SAFETY: GetStdHandle has no preconditions.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.ok()?;
        (!handle.is_invalid() && !handle.0.is_null()).then_some(handle)
    }

    /// Appends a line to the event file, if one was given.
    fn log_event(name: &str) {
        if let Some(path) = EVENT_FILE.get()
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(file, "{name}");
        }
    }

    /// Console control handler. Windows runs it on a thread of its own.
    unsafe extern "system" fn on_ctrl(ctrl: u32) -> BOOL {
        let name = match ctrl {
            CTRL_C_EVENT => "CTRL_C",
            CTRL_BREAK_EVENT => "CTRL_BREAK",
            CTRL_CLOSE_EVENT => "CTRL_CLOSE",
            _ => "CTRL_OTHER",
        };
        log_event(name);
        if let Some(out) = Out::open() {
            out.line(&format!("<<{name}>>"));
        }
        if ctrl == CTRL_CLOSE_EVENT {
            let delay = CLOSE_DELAY_MS.load(Ordering::Relaxed);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
                log_event("CTRL_CLOSE_HANDLER_RETURNED");
            }
        }
        // Handled: Ctrl-C and Ctrl-Break do not end the process; after a close event Windows
        // terminates it as soon as the handler returns.
        true.into()
    }

    fn install_handler() -> bool {
        // SAFETY: `on_ctrl` has the required signature and stays valid for the process's life.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), true) }.is_ok()
    }

    fn sleep_forever() -> ! {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    fn decode_hex(text: &str) -> Option<Vec<u8>> {
        if !text.len().is_multiple_of(2) {
            return None;
        }
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
            .collect()
    }

    /// Splits `--name value` options and `--flag` flags out of `args`.
    struct Options {
        raw: bool,
    }

    fn parse_options(args: &[String]) -> Option<Options> {
        let mut options = Options { raw: false };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--raw" => options.raw = true,
                "--event-file" => {
                    let _ = EVENT_FILE.set(PathBuf::from(rest.next()?));
                }
                "--close-delay-ms" => {
                    CLOSE_DELAY_MS.store(rest.next()?.parse().ok()?, Ordering::Relaxed);
                }
                _ => return None,
            }
        }
        Some(options)
    }

    pub(crate) fn run() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some((command, rest)) = args.split_first() else {
            return EXIT_USAGE;
        };
        match command.as_str() {
            "idle" => sleep_forever(),
            "exit" => rest.first().and_then(|code| code.parse().ok()).unwrap_or(EXIT_USAGE),
            "info" => info(rest),
            "write" => write(rest),
            "lines" => lines(rest),
            "flood" => flood(rest),
            "watch" => watch(rest),
            "spam" => spam(rest),
            "spawn-child" => spawn_child(),
            _ => EXIT_USAGE,
        }
    }

    fn info(vars: &[String]) -> i32 {
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        let out_mode = out.mode();
        let in_mode = stdin_handle().and_then(console_mode);
        // SAFETY: neither call has preconditions.
        let (output_cp, input_cp) = unsafe { (GetConsoleOutputCP(), GetConsoleCP()) };
        let size = out.size();
        out.line(&format!(
            "<<INFO out_mode={out_mode:x?} in_mode={in_mode:x?} ocp={output_cp} icp={input_cp} size={size:?}>>"
        ));
        if let Ok(cwd) = std::env::current_dir() {
            out.line(&format!("<<CWD {}>>", cwd.display()));
        }
        for name in vars {
            match std::env::var(name) {
                Ok(value) => out.line(&format!("<<ENV {name}={value}>>")),
                Err(_) => out.line(&format!("<<ENV {name} unset>>")),
            };
        }
        out.line(&format!("<<ENVCOUNT {}>>", std::env::vars_os().count()));
        out.line("<<INFO-END>>");
        0
    }

    fn write(chunks: &[String]) -> i32 {
        let Some(chunks) = chunks.iter().map(|hex| decode_hex(hex)).collect::<Option<Vec<_>>>()
        else {
            return EXIT_USAGE;
        };
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        if !out.enable_vt() {
            return EXIT_CONSOLE;
        }
        for chunk in &chunks {
            if !out.write(chunk) {
                return EXIT_CONSOLE;
            }
        }
        0
    }

    /// The text of line `i` of the `lines` command, without markers.
    fn line_text(i: u32) -> String {
        format!("line {i:05} the quick brown fox jumps over the dog")
    }

    fn lines(args: &[String]) -> i32 {
        let (Some(count), Some(chunk)) = (
            args.first().and_then(|n| n.parse::<u32>().ok()),
            args.get(1).and_then(|n| n.parse::<usize>().ok()),
        ) else {
            return EXIT_USAGE;
        };
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        if !out.enable_vt() {
            return EXIT_CONSOLE;
        }
        let mut pending: Vec<u8> = Vec::new();
        for i in 0..count {
            let line = format!(
                "\x1b]133;A;aid={i}\x1b\\{}\x1b]133;D;{};aid={i}\x1b\\\r\n",
                line_text(i),
                i % 256
            );
            if chunk == 0 {
                if !out.write(line.as_bytes()) {
                    return EXIT_CONSOLE;
                }
                continue;
            }
            pending.extend_from_slice(line.as_bytes());
            while pending.len() >= chunk {
                if !out.write(&pending[..chunk]) {
                    return EXIT_CONSOLE;
                }
                pending.drain(..chunk);
            }
        }
        if !out.write(&pending) || !out.line("<<LINES-END>>") {
            return EXIT_CONSOLE;
        }
        0
    }

    fn flood(args: &[String]) -> i32 {
        let (Some(mib), Some(chunk_kib)) = (
            args.first().and_then(|n| n.parse::<usize>().ok()),
            args.get(1).and_then(|n| n.parse::<usize>().ok()),
        ) else {
            return EXIT_USAGE;
        };
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        if !out.enable_vt() {
            return EXIT_CONSOLE;
        }
        // 78 printable characters + CR LF = 80 bytes per line.
        let line: Vec<u8> = (0..78u8).map(|i| b'!' + (i % 94)).chain(*b"\r\n").collect();
        let lines_per_chunk = (chunk_kib * 1024 / line.len()).max(1);
        let chunk = line.repeat(lines_per_chunk);
        let total = mib * 1024 * 1024;
        let mut written = 0usize;
        while written < total {
            if !out.write(&chunk) {
                return EXIT_CONSOLE;
            }
            written += chunk.len();
        }
        out.line(&format!("<<FLOOD-END {written}>>"));
        0
    }

    fn spam(args: &[String]) -> i32 {
        if parse_options(args).is_none() {
            return EXIT_USAGE;
        }
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        if !out.enable_vt() || !install_handler() {
            return EXIT_CONSOLE;
        }
        let chunk = "spam spam spam spam spam spam spam spam spam spam spam spam\r\n".repeat(64);
        loop {
            // A failed write (the console is going away) does not end the program: how it ends
            // is what the close tests observe.
            if !out.write(chunk.as_bytes()) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn spawn_child() -> i32 {
        let Some(out) = Out::open() else { return EXIT_CONSOLE };
        let Ok(exe) = std::env::current_exe() else { return EXIT_CONSOLE };
        match std::process::Command::new(exe).arg("idle").spawn() {
            Ok(child) => {
                out.line(&format!("<<GRANDCHILD {}>>", child.id()));
                sleep_forever()
            }
            Err(_) => EXIT_CONSOLE,
        }
    }

    fn watch(args: &[String]) -> i32 {
        let Some(options) = parse_options(args) else { return EXIT_USAGE };
        let (Some(out), Some(input)) = (Out::open(), stdin_handle()) else {
            return EXIT_CONSOLE;
        };
        let Some(original) = console_mode(input) else { return EXIT_CONSOLE };
        let mut mode = CONSOLE_MODE(original) | ENABLE_WINDOW_INPUT;
        if options.raw {
            // What a full-screen program does: no line editing, no echo, and Ctrl-C arrives as
            // a key instead of a control event.
            mode = CONSOLE_MODE(
                mode.0 & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT).0,
            );
        }
        // SAFETY: `input` is the open console input handle.
        if unsafe { SetConsoleMode(input, mode) }.is_err() || !out.enable_vt() || !install_handler()
        {
            return EXIT_CONSOLE;
        }
        if let Some((cols, rows)) = out.size() {
            out.line(&format!("<<SIZE {cols}x{rows}>>"));
        }
        out.line("<<READY>>");

        let mut records = [INPUT_RECORD::default(); 32];
        loop {
            let mut count = 0u32;
            // SAFETY: `input` is open; `records` and `count` are valid for writes.
            if unsafe { ReadConsoleInputW(input, &mut records, &mut count) }.is_err() {
                return EXIT_CONSOLE;
            }
            for record in &records[..count as usize] {
                match u32::from(record.EventType) {
                    KEY_EVENT => {
                        // SAFETY: EventType says the union holds a key event.
                        let key = unsafe { record.Event.KeyEvent };
                        // SAFETY: every bit pattern is a valid u16.
                        let unit = unsafe { key.uChar.UnicodeChar };
                        out.line(&format!(
                            "<<KEY down={} vk={} sc={} uc={} cs={:#x} rc={}>>",
                            u8::from(key.bKeyDown.as_bool()),
                            key.wVirtualKeyCode,
                            key.wVirtualScanCode,
                            unit,
                            key.dwControlKeyState,
                            key.wRepeatCount,
                        ));
                        if key.bKeyDown.as_bool() && unit == u16::from(b'q') {
                            out.line("<<QUIT>>");
                            return 0;
                        }
                    }
                    WINDOW_BUFFER_SIZE_EVENT => {
                        if let Some((cols, rows)) = out.size() {
                            log_event(&format!("SIZE {cols}x{rows}"));
                            out.line(&format!("<<SIZE {cols}x{rows}>>"));
                        }
                    }
                    FOCUS_EVENT => {}
                    other => {
                        out.line(&format!("<<EVENT {other}>>"));
                    }
                }
            }
        }
    }
}
