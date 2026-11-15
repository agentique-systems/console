//! Test fixture of the ConPTY fidelity suite (spec §5.8, §19.2 Spike E part 1).
//!
//! A console program that runs a script of steps, so that a test controls exactly which bytes
//! reach the console, how they are cut into console writes, and when; and that reports what it
//! reads from its console input. No shell is involved. Reports are lines `<<NAME detail>>`.
//!
//! Usage: `fidelity-fixture @<script file>` (one step per line) or `fidelity-fixture <step>…`.
//!
//! | Step | Behaviour |
//! |---|---|
//! | `w:HEX` | one `WriteFile` of the bytes |
//! | `wn:N:HEX` | the bytes in `WriteFile` calls of N bytes |
//! | `wb:HEX` | the bytes one `WriteFile` per byte |
//! | `s:MS` | sleep |
//! | `ocp:N`, `icp:N` | `SetConsoleOutputCP`, `SetConsoleCP` |
//! | `in:cooked`, `in:raw`, `in:vt` | console input mode: line editing and echo; raw; raw with `ENABLE_VIRTUAL_TERMINAL_INPUT` |
//! | `vt:0`, `vt:1` | clear or set `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on the output |
//! | `rf` | from now on, report every `ReadFile` of the console input as `<<RF hex>>` |
//! | `rk` | from now on, report every console input record as `<<KEY …>>` or `<<EV …>>` |
//! | `info` | report console modes, code pages, and window size |
//! | `wcw:HEX` | `WriteConsoleW` of the UTF-8 text given in hex |
//! | `cur:X:Y` | `SetConsoleCursorPosition` (zero-based) |
//! | `title:HEX` | `SetConsoleTitleW` of the UTF-8 text given in hex |
//! | `x:STEP|STEP…` | run this program with those steps on the same console; wait; report `<<X-EXIT code>>` |
//! | `vol:SEED:MIB` | the volume stream of `stream.rs`, then `<<VOL-END>>` |
//! | `hold` | sleep until ended from outside |
//!
//! Every report is written with one `WriteFile` call. The program exits with 0 after its last
//! step, 64 on a usage error, 90 when a console call fails. It never ships with Console.

#[cfg(windows)]
mod stream;

#[cfg(not(windows))]
fn main() {
    eprintln!("fidelity-fixture only does something on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(fixture::run());
}

#[cfg(windows)]
mod fixture {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::mem::ManuallyDrop;
    use std::os::windows::io::FromRawHandle;
    use std::time::Duration;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, COORD, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        FOCUS_EVENT, GetConsoleCP, GetConsoleMode, GetConsoleOutputCP, GetConsoleScreenBufferInfo,
        GetStdHandle, INPUT_RECORD, KEY_EVENT, MENU_EVENT, MOUSE_EVENT, ReadConsoleInputW,
        STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleCursorPosition,
        SetConsoleMode, SetConsoleOutputCP, SetConsoleTitleW, WINDOW_BUFFER_SIZE_EVENT,
        WriteConsoleW,
    };
    use windows::core::PCWSTR;

    use crate::stream;

    /// Usage error.
    const EXIT_USAGE: i32 = 64;
    /// A console call failed.
    const EXIT_CONSOLE: i32 = 90;

    fn std_handle(which: STD_HANDLE) -> Option<HANDLE> {
        // SAFETY: GetStdHandle has no preconditions.
        let handle = unsafe { GetStdHandle(which) }.ok()?;
        (!handle.is_invalid() && !handle.0.is_null()).then_some(handle)
    }

    /// A standard handle as a `File`, so that `write` and `read` are single `WriteFile` and
    /// `ReadFile` calls on exactly the bytes given (Rust's `Stdout` would re-encode them).
    /// `ManuallyDrop` keeps the `File` from closing a handle this program does not own.
    fn file(handle: HANDLE) -> ManuallyDrop<File> {
        // SAFETY: the handle is one of this process's open standard handles; it is never closed
        // through this `File`.
        ManuallyDrop::new(unsafe { File::from_raw_handle(handle.0) })
    }

    /// Writes `bytes` with one `WriteFile` call. A console accepts every byte in one call; if it
    /// ever does not, the rest follows in further calls and `<<SHORT-WRITE>>` says so.
    fn write_once(out: &File, bytes: &[u8]) -> bool {
        let mut rest = bytes;
        let mut first = true;
        while !rest.is_empty() {
            match (&*out).write(rest) {
                Ok(0) | Err(_) => return false,
                Ok(n) => {
                    if !first || n < rest.len() {
                        let _ = (&*out).write(b"<<SHORT-WRITE>>\r\n");
                    }
                    first = false;
                    rest = &rest[n..];
                }
            }
        }
        true
    }

    fn report(out: &File, text: &str) -> bool {
        write_once(out, format!("<<{text}>>\r\n").as_bytes())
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

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn wide(bytes: &[u8]) -> Option<Vec<u16>> {
        Some(std::str::from_utf8(bytes).ok()?.encode_utf16().collect())
    }

    fn console_mode(handle: HANDLE) -> Option<u32> {
        let mut mode = CONSOLE_MODE(0);
        // SAFETY: `mode` is a valid out-pointer; an invalid handle makes the call fail.
        unsafe { GetConsoleMode(handle, &mut mode) }.ok()?;
        Some(mode.0)
    }

    fn info(out: &File, output: HANDLE, input: Option<HANDLE>) -> bool {
        let mut buffer = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: the handle is open and `buffer` is a valid out-pointer.
        let size = unsafe { GetConsoleScreenBufferInfo(output, &mut buffer) }.ok().map(|()| {
            let window = buffer.srWindow;
            (
                i32::from(window.Right) - i32::from(window.Left) + 1,
                i32::from(window.Bottom) - i32::from(window.Top) + 1,
            )
        });
        // SAFETY: neither call has preconditions.
        let (ocp, icp) = unsafe { (GetConsoleOutputCP(), GetConsoleCP()) };
        report(
            out,
            &format!(
                "INFO omode={:x?} imode={:x?} ocp={ocp} icp={icp} size={size:?}",
                console_mode(output),
                input.and_then(console_mode),
            ),
        )
    }

    /// Reports every `ReadFile` of the console input, on a thread of its own, until the
    /// process exits.
    fn report_reads(input: HANDLE, output: HANDLE) {
        let (input, output) = (input.0 as usize, output.0 as usize);
        std::thread::spawn(move || {
            let (input, output) = (file(HANDLE(input as _)), file(HANDLE(output as _)));
            let mut buf = [0u8; 4096];
            loop {
                match (&*input).read(&mut buf) {
                    Ok(n) => {
                        if !report(&output, &format!("RF {}", hex(&buf[..n]))) {
                            return;
                        }
                    }
                    Err(error) => {
                        report(&output, &format!("RF-ERROR {error}"));
                        return;
                    }
                }
            }
        });
    }

    /// Reports every console input record, on a thread of its own, until the process exits.
    fn report_records(input: HANDLE, output: HANDLE) {
        let (input, output) = (input.0 as usize, output.0 as usize);
        std::thread::spawn(move || {
            let (input, out) = (HANDLE(input as _), file(HANDLE(output as _)));
            let mut records = [INPUT_RECORD::default(); 64];
            loop {
                let mut count = 0u32;
                // SAFETY: `input` is the open console input handle; `records` and `count` are
                // valid for writes.
                if unsafe { ReadConsoleInputW(input, &mut records, &mut count) }.is_err() {
                    report(&out, "RK-ERROR");
                    return;
                }
                for record in &records[..count as usize] {
                    let text = match u32::from(record.EventType) {
                        KEY_EVENT => {
                            // SAFETY: EventType says the union holds a key event.
                            let key = unsafe { record.Event.KeyEvent };
                            // SAFETY: every bit pattern is a valid u16.
                            let unit = unsafe { key.uChar.UnicodeChar };
                            format!(
                                "KEY d={} vk={} sc={} uc={} cs={:#x} rc={}",
                                u8::from(key.bKeyDown.as_bool()),
                                key.wVirtualKeyCode,
                                key.wVirtualScanCode,
                                unit,
                                key.dwControlKeyState,
                                key.wRepeatCount,
                            )
                        }
                        FOCUS_EVENT => {
                            // SAFETY: EventType says the union holds a focus event.
                            let focus = unsafe { record.Event.FocusEvent };
                            format!("EV focus set={}", u8::from(focus.bSetFocus.as_bool()))
                        }
                        MOUSE_EVENT => "EV mouse".to_owned(),
                        MENU_EVENT => "EV menu".to_owned(),
                        WINDOW_BUFFER_SIZE_EVENT => "EV size".to_owned(),
                        other => format!("EV {other}"),
                    };
                    if !report(&out, &text) {
                        return;
                    }
                }
            }
        });
    }

    fn set_input_mode(input: HANDLE, which: &str) -> bool {
        let Some(original) = console_mode(input) else { return false };
        let line = (ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT).0;
        let mode = match which {
            "cooked" => (original | line) & !ENABLE_VIRTUAL_TERMINAL_INPUT.0,
            "raw" => original & !line & !ENABLE_VIRTUAL_TERMINAL_INPUT.0,
            "vt" => (original & !line) | ENABLE_VIRTUAL_TERMINAL_INPUT.0,
            _ => return false,
        };
        // SAFETY: `input` is the open console input handle.
        unsafe { SetConsoleMode(input, CONSOLE_MODE(mode)) }.is_ok()
    }

    /// Runs one step; `Err` carries the exit code.
    fn step(step: &str, out: &File, output: HANDLE, input: Option<HANDLE>) -> Result<(), i32> {
        let (name, arg) = step.split_once(':').unwrap_or((step, ""));
        let ok = |done: bool| if done { Ok(()) } else { Err(EXIT_CONSOLE) };
        let number = |text: &str| text.parse::<u64>().map_err(|_| EXIT_USAGE);
        match name {
            "w" => ok(write_once(out, &decode_hex(arg).ok_or(EXIT_USAGE)?)),
            "wb" => {
                let bytes = decode_hex(arg).ok_or(EXIT_USAGE)?;
                ok(bytes.iter().all(|byte| write_once(out, std::slice::from_ref(byte))))
            }
            "wn" => {
                let (size, data) = arg.split_once(':').ok_or(EXIT_USAGE)?;
                let size = number(size)? as usize;
                let bytes = decode_hex(data).ok_or(EXIT_USAGE)?;
                if size == 0 {
                    return Err(EXIT_USAGE);
                }
                ok(bytes.chunks(size).all(|chunk| write_once(out, chunk)))
            }
            "s" => {
                std::thread::sleep(Duration::from_millis(number(arg)?));
                Ok(())
            }
            "ocp" => {
                let page = number(arg)? as u32;
                // SAFETY: no preconditions.
                ok(unsafe { SetConsoleOutputCP(page) }.is_ok())
            }
            "icp" => {
                let page = number(arg)? as u32;
                // SAFETY: no preconditions.
                ok(unsafe { SetConsoleCP(page) }.is_ok())
            }
            "in" => ok(input.is_some_and(|input| set_input_mode(input, arg))),
            "vt" => {
                let mode = console_mode(output).ok_or(EXIT_CONSOLE)?;
                let vt = ENABLE_VIRTUAL_TERMINAL_PROCESSING.0;
                let mode = if arg == "1" { mode | vt } else { mode & !vt };
                // SAFETY: `output` is the open console output handle.
                ok(unsafe { SetConsoleMode(output, CONSOLE_MODE(mode)) }.is_ok())
            }
            "rf" => {
                report_reads(input.ok_or(EXIT_CONSOLE)?, output);
                Ok(())
            }
            "rk" => {
                report_records(input.ok_or(EXIT_CONSOLE)?, output);
                Ok(())
            }
            "info" => ok(info(out, output, input)),
            "wcw" => {
                let text = wide(&decode_hex(arg).ok_or(EXIT_USAGE)?).ok_or(EXIT_USAGE)?;
                let mut written = 0u32;
                // SAFETY: the handle is the open console output; the buffer outlives the call.
                ok(unsafe { WriteConsoleW(output, &text, Some(&mut written), None) }.is_ok())
            }
            "cur" => {
                let (x, y) = arg.split_once(':').ok_or(EXIT_USAGE)?;
                let at = COORD { X: number(x)? as i16, Y: number(y)? as i16 };
                // SAFETY: the handle is the open console output.
                ok(unsafe { SetConsoleCursorPosition(output, at) }.is_ok())
            }
            "title" => {
                let mut text = wide(&decode_hex(arg).ok_or(EXIT_USAGE)?).ok_or(EXIT_USAGE)?;
                text.push(0);
                // SAFETY: `text` is NUL-terminated UTF-16 that outlives the call.
                ok(unsafe { SetConsoleTitleW(PCWSTR(text.as_ptr())) }.is_ok())
            }
            "x" => {
                let exe = std::env::current_exe().map_err(|_| EXIT_CONSOLE)?;
                let status = std::process::Command::new(exe)
                    .args(arg.split('|'))
                    .status()
                    .map_err(|_| EXIT_CONSOLE)?;
                ok(report(out, &format!("X-EXIT {}", status.code().unwrap_or(-1))))
            }
            "vol" => {
                let (seed, mib) = arg.split_once(':').ok_or(EXIT_USAGE)?;
                let stream = stream::generate(number(seed)?, number(mib)? as usize * 1024 * 1024);
                let mut at = 0;
                for size in &stream.writes {
                    if !write_once(out, &stream.data[at..at + size]) {
                        return Err(EXIT_CONSOLE);
                    }
                    at += size;
                }
                ok(report(out, "VOL-END"))
            }
            "hold" => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            _ => Err(EXIT_USAGE),
        }
    }

    pub(crate) fn run() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let steps: Vec<String> = match args.as_slice() {
            [single] if single.starts_with('@') => match std::fs::read_to_string(&single[1..]) {
                Ok(text) => text.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect(),
                Err(_) => return EXIT_USAGE,
            },
            _ => args,
        };
        let Some(output) = std_handle(STD_OUTPUT_HANDLE) else { return EXIT_CONSOLE };
        let input = std_handle(STD_INPUT_HANDLE);
        let out = file(output);
        for text in &steps {
            if let Err(code) = step(text, &out, output, input) {
                report(&out, &format!("STEP-FAILED {text:.40}"));
                return code;
            }
        }
        0
    }
}
