//! Test fixture of the PTY adapter contract suite (WP M1-07; spec §14.1 "Platform adapters").
//!
//! The same program on Windows, Linux, and macOS: it writes exact bytes to its terminal and
//! reports what the terminal tells it, so that no shell influences what the contract tests
//! see. It is driven entirely by its arguments and never ships with Console.
//!
//! | Command | Behaviour |
//! |---|---|
//! | `exit CODE` | exit with CODE |
//! | `idle [--stubborn] [--announce]` | sleep forever; with a flag, print `<<IDLE>>` first, otherwise never touch the terminal |
//! | `write HEX…` | write each hex-decoded argument with one write call, then exit 0 |
//! | `burst BYTES` | write BYTES bytes of numbered 64-byte lines as fast as possible, then exit 0 at once |
//! | `env` | report the working directory (`CWD`) and the complete environment (`ENV`) |
//! | `args [ARG…]` | report the arguments after `args`, each followed by a NUL (`ARGS`) |
//! | `fds` | POSIX only: report the open descriptors from 3 to 255, one byte each (`FDS`) |
//! | `echo-input` | print `<<READY>>`, read raw input up to `<<END>>`, report it (`IN`), exit 0 |
//! | `watch [--stubborn] [--spawn-child]` | print `<<SIZE CxR>>` and `<<READY>>`; then report resizes (`<<SIZE CxR>>`), interrupts (`<<INTERRUPT>>`), and a hang-up (`<<HANGUP>>`, exit 3); `q` on the input prints `<<QUIT>>` and exits 0 |
//! | `tty` | POSIX only: report the session, process group, controlling terminal, and UTF-8 mode |
//! | `inherited NAME…` | report for each NAME (a handle or descriptor number) whether it is an open pipe in this process: one byte each, 1 or 0 (`INH`) |
//! | `pipe-read NAME` | read the inherited pipe NAME to its end and report what arrived (`PIPE`), then exit 0 |
//! | `pipe-write NAME HEX` | write the hex-decoded bytes to the inherited pipe NAME, close it, print `<<WROTE>>`, then sleep until ended |
//! | `await-pipe` | print `<<AWAIT>>`, read a pipe end's name from the terminal (up to CR), report whether that handle is inheritable (`<<INHERIT 0>>` or `<<INHERIT 1>>`, Windows), then read the pipe to its end and report it (`PIPE`) |
//! | `relay FROM TO` | copy the inherited pipe FROM to standard output and standard input to the inherited pipe TO, until either ends (a test stand-in for shells that cannot open inherited handles themselves) |
//!
//! `--stubborn` makes the program survive a graceful end: it ignores `SIGHUP`, and on Windows
//! never returns from its `CTRL_CLOSE_EVENT` handler. `--spawn-child` starts a grandchild
//! (`idle --stubborn`) first and prints `<<GRANDCHILD pid>>`; the grandchild prints `<<IDLE>>`
//! once it is ready.
//!
//! A *report* is binary-safe and independent of the terminal width: lines `TAG:<hex of up to
//! 32 bytes>`, then a line `TAG.`. Every line ends with CR LF, and the terminal is put into a
//! mode in which the bytes written are the bytes that arrive.

use std::time::Duration;

/// Usage error.
const EXIT_USAGE: i32 = 64;
/// A terminal call failed.
const EXIT_TERMINAL: i32 = 90;
/// Exit code of a `watch` that received a hang-up and handled it.
const EXIT_HANGUP: i32 = 3;

/// Ends the input of `echo-input`.
const SENTINEL: &[u8] = b"<<END>>";

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        return EXIT_USAGE;
    };
    match command.as_str() {
        "exit" => rest.first().and_then(|code| code.parse().ok()).unwrap_or(EXIT_USAGE),
        "idle" => idle(rest),
        "write" => write(rest),
        "burst" => burst(rest),
        "env" => env(),
        "args" => args_report(rest),
        "fds" => fds(),
        "echo-input" => echo_input(),
        "watch" => watch(rest),
        "tty" => tty(),
        "inherited" => inherited(rest),
        "pipe-read" => pipe_read(rest),
        "pipe-write" => pipe_write(rest),
        "relay" => relay(rest),
        "await-pipe" => await_pipe(),
        _ => EXIT_USAGE,
    }
}

fn await_pipe() -> i32 {
    use std::io::Read;
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let Some(mut input) = sys::Input::raw() else { return EXIT_TERMINAL };
    if !line(&out, "<<AWAIT>>") {
        return EXIT_TERMINAL;
    }
    let mut typed = Vec::new();
    while !typed.contains(&b'\r') {
        if !input.read(&mut typed) {
            return EXIT_TERMINAL;
        }
    }
    let name =
        String::from_utf8_lossy(&typed[..typed.iter().position(|&b| b == b'\r').unwrap_or(0)])
            .trim()
            .to_owned();
    if let Some(inheritable) = sys::inheritable(&name)
        && !line(&out, &format!("<<INHERIT {}>>", u8::from(inheritable)))
    {
        return EXIT_TERMINAL;
    }
    // SAFETY: the test handed this handle over for this program's own use, and nothing else in
    // this program owns it; it is claimed once.
    let Ok(mut pipe) = (unsafe { console_pty::InheritedPipe::claim(&name) }) else {
        return EXIT_USAGE;
    };
    let mut received = Vec::new();
    if pipe.read_to_end(&mut received).is_err() {
        return EXIT_TERMINAL;
    }
    if report(&out, "PIPE", &received) { 0 } else { EXIT_TERMINAL }
}

fn relay(args: &[String]) -> i32 {
    use std::io::{Read, Write};
    let [from, to] = args else { return EXIT_USAGE };
    let (Some(mut from), Some(mut to)) = (sys::take_pipe(from), sys::take_pipe(to)) else {
        return EXIT_USAGE;
    };
    // The relay shares the terminal with the shell it serves: Ctrl-C meant for a run must not
    // end it.
    if !sys::ignore_interrupts() {
        return EXIT_TERMINAL;
    }
    let outbound = std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        let mut buf = [0u8; 8192];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 || stdout.write_all(&buf[..n]).and_then(|()| stdout.flush()).is_err() {
                break;
            }
        }
    });
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 8192];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 || to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    drop(to);
    // The other direction ends when the host closes its end.
    let _ = outbound.join();
    0
}

fn inherited(names: &[String]) -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let Some(open) = names.iter().map(|name| sys::is_open_pipe(name)).collect::<Option<Vec<_>>>()
    else {
        return EXIT_USAGE;
    };
    let bytes: Vec<u8> = open.into_iter().map(u8::from).collect();
    if report(&out, "INH", &bytes) { 0 } else { EXIT_TERMINAL }
}

fn pipe_read(args: &[String]) -> i32 {
    use std::io::Read;
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let Some(mut pipe) = args.first().and_then(|name| sys::take_pipe(name)) else {
        return EXIT_USAGE;
    };
    let mut received = Vec::new();
    if pipe.read_to_end(&mut received).is_err() {
        return EXIT_TERMINAL;
    }
    if report(&out, "PIPE", &received) { 0 } else { EXIT_TERMINAL }
}

fn pipe_write(args: &[String]) -> i32 {
    use std::io::Write;
    let [name, bytes] = args else { return EXIT_USAGE };
    let (Some(mut pipe), Some(bytes)) = (sys::take_pipe(name), decode_hex(bytes)) else {
        return EXIT_USAGE;
    };
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    if pipe.write_all(&bytes).is_err() {
        return EXIT_TERMINAL;
    }
    drop(pipe);
    if !line(&out, "<<WROTE>>") {
        return EXIT_TERMINAL;
    }
    sleep_forever()
}

struct Options {
    stubborn: bool,
    spawn_child: bool,
    announce: bool,
}

fn parse_options(args: &[String]) -> Option<Options> {
    let mut options = Options { stubborn: false, spawn_child: false, announce: false };
    for arg in args {
        match arg.as_str() {
            "--stubborn" => options.stubborn = true,
            "--spawn-child" => options.spawn_child = true,
            "--announce" => options.announce = true,
            _ => return None,
        }
    }
    Some(options)
}

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn line(out: &sys::Out, text: &str) -> bool {
    out.write(format!("{text}\r\n").as_bytes())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// Writes a report (see the module documentation). Whole lines only, a few kilobytes per
/// write, so that no write starts in the middle of a line.
fn report(out: &sys::Out, tag: &str, bytes: &[u8]) -> bool {
    let mut pending = String::new();
    for chunk in bytes.chunks(32) {
        pending.push_str(&format!("{tag}:{}\r\n", hex(chunk)));
        if pending.len() >= 8 * 1024 {
            if !out.write(pending.as_bytes()) {
                return false;
            }
            pending.clear();
        }
    }
    pending.push_str(&format!("{tag}.\r\n"));
    out.write(pending.as_bytes())
}

fn idle(args: &[String]) -> i32 {
    let Some(options) = parse_options(args) else { return EXIT_USAGE };
    if options.stubborn && !sys::install_handlers(true, false) {
        return EXIT_TERMINAL;
    }
    // Tests must not act before the handlers are in place (or, for a program without
    // handlers, before it has attached to its terminal).
    if options.stubborn || options.announce {
        let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
        if !line(&out, "<<IDLE>>") {
            return EXIT_TERMINAL;
        }
    }
    sleep_forever()
}

fn write(chunks: &[String]) -> i32 {
    let Some(chunks) = chunks.iter().map(|hex| decode_hex(hex)).collect::<Option<Vec<_>>>() else {
        return EXIT_USAGE;
    };
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    for chunk in &chunks {
        if !out.write(chunk) {
            return EXIT_TERMINAL;
        }
    }
    0
}

/// Line `i` of the `burst` command: 64 bytes, numbered, ending in CR LF. The contract suite
/// builds the same lines to compare against.
fn burst_line(i: usize) -> Vec<u8> {
    let filler: String = (0..54).map(|k| char::from(b'!' + ((i + k) % 94) as u8)).collect();
    format!("{i:07}:{filler}\r\n").into_bytes()
}

fn burst(args: &[String]) -> i32 {
    let Some(bytes) = args.first().and_then(|n| n.parse::<usize>().ok()) else {
        return EXIT_USAGE;
    };
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    // 1024 lines (64 KiB) per write; every write starts at the start of a line.
    let mut chunk = Vec::with_capacity(64 * 1024);
    for i in 0..bytes / 64 {
        chunk.extend_from_slice(&burst_line(i));
        if chunk.len() >= 64 * 1024 {
            if !out.write(&chunk) {
                return EXIT_TERMINAL;
            }
            chunk.clear();
        }
    }
    if !out.write(&chunk) {
        return EXIT_TERMINAL;
    }
    // Exit immediately: whether the tail of the burst survives that is what is being tested.
    0
}

fn env() -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let Ok(cwd) = std::env::current_dir() else { return EXIT_TERMINAL };
    let mut vars = Vec::new();
    for (name, value) in std::env::vars_os() {
        vars.extend_from_slice(name.as_encoded_bytes());
        vars.push(b'=');
        vars.extend_from_slice(value.as_encoded_bytes());
        vars.push(0);
    }
    if report(&out, "CWD", cwd.as_os_str().as_encoded_bytes()) && report(&out, "ENV", &vars) {
        0
    } else {
        EXIT_TERMINAL
    }
}

fn args_report(args: &[String]) -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let mut bytes = Vec::new();
    for arg in args {
        bytes.extend_from_slice(arg.as_bytes());
        bytes.push(0);
    }
    if report(&out, "ARGS", &bytes) { 0 } else { EXIT_TERMINAL }
}

#[cfg(unix)]
fn fds() -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    if report(&out, "FDS", &sys::open_descriptors()) { 0 } else { EXIT_TERMINAL }
}

#[cfg(not(unix))]
fn fds() -> i32 {
    EXIT_USAGE
}

fn echo_input() -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    let Some(mut input) = sys::Input::raw() else { return EXIT_TERMINAL };
    if !line(&out, "<<READY>>") {
        return EXIT_TERMINAL;
    }
    let mut received = Vec::new();
    loop {
        let searched = received.len().saturating_sub(SENTINEL.len() - 1);
        if !input.read(&mut received) {
            return EXIT_TERMINAL;
        }
        if let Some(at) =
            received[searched..].windows(SENTINEL.len()).position(|window| window == SENTINEL)
        {
            received.truncate(searched + at);
            break;
        }
    }
    if report(&out, "IN", &received) { 0 } else { EXIT_TERMINAL }
}

fn watch(args: &[String]) -> i32 {
    let Some(options) = parse_options(args) else { return EXIT_USAGE };
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    if !sys::install_handlers(options.stubborn, true) {
        return EXIT_TERMINAL;
    }
    if options.spawn_child {
        let Ok(exe) = std::env::current_exe() else { return EXIT_TERMINAL };
        // The grandchild shares the terminal and, on POSIX, the process group.
        match std::process::Command::new(exe).args(["idle", "--stubborn"]).spawn() {
            Ok(child) => line(&out, &format!("<<GRANDCHILD {}>>", child.id())),
            Err(_) => return EXIT_TERMINAL,
        };
    }
    sys::watch(&out)
}

#[cfg(unix)]
fn tty() -> i32 {
    let Some(out) = sys::Out::open() else { return EXIT_TERMINAL };
    if line(&out, &sys::tty_report()) { 0 } else { EXIT_TERMINAL }
}

#[cfg(not(unix))]
fn tty() -> i32 {
    EXIT_USAGE
}

#[cfg(unix)]
mod sys {
    use std::io::{stdin, stdout};

    use rustix::io::Errno;
    use rustix::termios::{LocalModes, OptionalActions, OutputModes, SpecialCodeIndex};

    use super::EXIT_HANGUP;

    /// The terminal as an output: descriptor 1, with output post-processing off, so that a
    /// line feed is not turned into CR LF and the bytes written are the bytes that arrive.
    pub(crate) struct Out;

    impl Out {
        pub(crate) fn open() -> Option<Out> {
            let mut modes = rustix::termios::tcgetattr(stdout()).ok()?;
            modes.output_modes.remove(OutputModes::OPOST);
            rustix::termios::tcsetattr(stdout(), OptionalActions::Now, &modes).ok()?;
            Some(Out)
        }

        pub(crate) fn write(&self, mut bytes: &[u8]) -> bool {
            while !bytes.is_empty() {
                match rustix::io::write(stdout(), bytes) {
                    Ok(n) => bytes = &bytes[n..],
                    Err(Errno::INTR) => {}
                    Err(_) => return false,
                }
            }
            true
        }
    }

    /// The terminal as an input, in raw mode: no line editing, no echo, no signal keys, and
    /// every byte as it was sent.
    pub(crate) struct Input;

    impl Input {
        pub(crate) fn raw() -> Option<Input> {
            let mut modes = rustix::termios::tcgetattr(stdin()).ok()?;
            modes.make_raw();
            rustix::termios::tcsetattr(stdin(), OptionalActions::Now, &modes).ok()?;
            Some(Input)
        }

        /// Appends the input that is available, waiting for at least one byte. Returns
        /// `false` at the end of the input or on an error.
        pub(crate) fn read(&mut self, into: &mut Vec<u8>) -> bool {
            let mut buf = [0u8; 4096];
            loop {
                match rustix::io::read(stdin(), &mut buf[..]) {
                    Ok(0) | Err(Errno::IO) => return false,
                    Ok(n) => {
                        into.extend_from_slice(&buf[..n]);
                        return true;
                    }
                    Err(Errno::INTR) => {}
                    Err(_) => return false,
                }
            }
        }
    }

    /// Writes to descriptor 1 from a signal handler: `write` is async-signal-safe.
    fn write_raw(mut bytes: &[u8]) {
        while !bytes.is_empty() {
            // SAFETY: the pointer and length describe `bytes`, which is valid for the call.
            let n = unsafe { libc::write(1, bytes.as_ptr().cast(), bytes.len()) };
            if n <= 0 {
                return;
            }
            bytes = &bytes[n as usize..];
        }
    }

    extern "C" fn on_interrupt(_signal: libc::c_int) {
        write_raw(b"<<INTERRUPT>>\r\n");
    }

    extern "C" fn on_hangup(_signal: libc::c_int) {
        write_raw(b"<<HANGUP>>\r\n");
        // SAFETY: `_exit` is async-signal-safe and does not return.
        unsafe { libc::_exit(EXIT_HANGUP) };
    }

    extern "C" fn on_resize(_signal: libc::c_int) {
        report_size();
    }

    /// Appends the decimal digits of `value` to `line` without allocating.
    fn push_number(line: &mut [u8; 32], len: &mut usize, value: u16) {
        let mut digits = [0u8; 5];
        let mut count = 0;
        let mut rest = value;
        loop {
            digits[count] = b'0' + (rest % 10) as u8;
            count += 1;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        for digit in digits[..count].iter().rev() {
            line[*len] = *digit;
            *len += 1;
        }
    }

    fn push_text(line: &mut [u8; 32], len: &mut usize, text: &[u8]) {
        line[*len..*len + text.len()].copy_from_slice(text);
        *len += text.len();
    }

    /// Writes `<<SIZE CxR>>`. Async-signal-safe: `ioctl`, `write`, and no allocation.
    fn report_size() {
        // SAFETY: all-zero bytes are a valid `winsize`.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ writes a `winsize` through the pointer, which is valid.
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ as _, &raw mut size) } != 0 {
            return;
        }
        // "<<SIZE 65535x65535>>\r\n" is 22 bytes.
        let mut line = [0u8; 32];
        let mut len = 0;
        push_text(&mut line, &mut len, b"<<SIZE ");
        push_number(&mut line, &mut len, size.ws_col);
        push_text(&mut line, &mut len, b"x");
        push_number(&mut line, &mut len, size.ws_row);
        push_text(&mut line, &mut len, b">>\r\n");
        write_raw(&line[..len]);
    }

    fn handle(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) -> bool {
        // SAFETY: `handler` only calls async-signal-safe functions and stays valid for the
        // life of the process.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) != libc::SIG_ERR }
    }

    /// `stubborn`: ignore the hang-up (a grandchild started afterwards inherits that).
    /// `report`: print a marker for an interrupt, a resize, and a hang-up that is not ignored
    /// (and exit with `EXIT_HANGUP` after that one).
    pub(crate) fn install_handlers(stubborn: bool, report: bool) -> bool {
        let hangup = if stubborn {
            // SAFETY: SIG_IGN is a valid disposition for SIGHUP.
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) != libc::SIG_ERR }
        } else {
            !report || handle(libc::SIGHUP, on_hangup)
        };
        hangup
            && (!report
                || (handle(libc::SIGINT, on_interrupt) && handle(libc::SIGWINCH, on_resize)))
    }

    pub(crate) fn watch(out: &Out) -> i32 {
        // Keys arrive one by one and are not echoed; Ctrl-C stays a signal key (ISIG).
        let Ok(mut modes) = rustix::termios::tcgetattr(stdin()) else {
            return super::EXIT_TERMINAL;
        };
        modes.local_modes.remove(LocalModes::ICANON | LocalModes::ECHO);
        modes.special_codes[SpecialCodeIndex::VMIN] = 1;
        modes.special_codes[SpecialCodeIndex::VTIME] = 0;
        if rustix::termios::tcsetattr(stdin(), OptionalActions::Now, &modes).is_err() {
            return super::EXIT_TERMINAL;
        }
        report_size();
        super::line(out, "<<READY>>");
        let mut key = [0u8; 1];
        loop {
            match rustix::io::read(stdin(), &mut key[..]) {
                Ok(0) | Err(Errno::IO) => return super::EXIT_TERMINAL,
                Ok(_) if key[0] == b'q' => {
                    super::line(out, "<<QUIT>>");
                    return 0;
                }
                // Other keys, and reads interrupted by a signal handler: carry on.
                Ok(_) | Err(Errno::INTR) => {}
                Err(_) => return super::EXIT_TERMINAL,
            }
        }
    }

    /// Whether descriptor `name` is an open pipe here; `None` if `name` is not a number.
    pub(crate) fn is_open_pipe(name: &str) -> Option<bool> {
        let fd: libc::c_int = name.parse().ok()?;
        // SAFETY: all-zero bytes are a valid `stat`.
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` fails for a descriptor that is not open; `info` is valid for writes.
        let open = unsafe { libc::fstat(fd, &raw mut info) } == 0;
        Some(open && (info.st_mode & libc::S_IFMT) == libc::S_IFIFO)
    }

    /// Descriptors have no inheritance flag of their own here (close-on-exec is the parent's
    /// business): nothing to report.
    pub(crate) fn inheritable(_name: &str) -> Option<bool> {
        None
    }

    /// Ignores `SIGINT` from now on.
    pub(crate) fn ignore_interrupts() -> bool {
        // SAFETY: SIG_IGN is a valid disposition for SIGINT.
        unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) != libc::SIG_ERR }
    }

    /// Takes ownership of the inherited descriptor `name`, if it is an open pipe.
    pub(crate) fn take_pipe(name: &str) -> Option<std::fs::File> {
        use std::os::fd::FromRawFd;
        if !is_open_pipe(name)? {
            return None;
        }
        let fd: libc::c_int = name.parse().ok()?;
        // SAFETY: the descriptor is open, was inherited for this program, and nothing else in
        // this process uses it.
        Some(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// The descriptors from 3 to 255 that are open in this process.
    pub(crate) fn open_descriptors() -> Vec<u8> {
        // SAFETY: F_GETFD reads the flags of a descriptor and fails for one that is not open.
        (3..=255u8).filter(|&fd| unsafe { libc::fcntl(fd.into(), libc::F_GETFD) } != -1).collect()
    }

    /// Whether the terminal on standard input is in UTF-8 mode (`IUTF8`), where that exists.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios"))]
    fn utf8_mode() -> bool {
        rustix::termios::tcgetattr(stdin())
            .is_ok_and(|modes| modes.input_modes.contains(rustix::termios::InputModes::IUTF8))
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    fn utf8_mode() -> bool {
        false
    }

    /// `<<TTY pid=… sid=… pgid=… tty_sid=… fg=… dev_tty=… utf8=…>>`: this process, its session
    /// and process group, the session and foreground process group of the terminal on
    /// standard input, whether `/dev/tty` (the controlling terminal) can be opened, and
    /// whether the terminal is in UTF-8 mode. `0` stands for a value that could not be read.
    pub(crate) fn tty_report() -> String {
        let raw = |pid: rustix::io::Result<rustix::process::Pid>| {
            pid.map_or(0, |pid| pid.as_raw_nonzero().get())
        };
        let dev_tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").is_ok();
        format!(
            "<<TTY pid={} sid={} pgid={} tty_sid={} fg={} dev_tty={dev_tty} utf8={}>>",
            rustix::process::getpid().as_raw_nonzero().get(),
            raw(rustix::process::getsid(None)),
            raw(rustix::process::getpgid(None)),
            raw(rustix::termios::tcgetsid(stdin())),
            raw(rustix::termios::tcgetpgrp(stdin())),
            utf8_mode(),
        )
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::File;
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
        ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT, GetConsoleMode,
        GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
        ReadConsoleW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
        SetConsoleOutputCP, WINDOW_BUFFER_SIZE_EVENT,
    };
    use windows::core::BOOL;

    use super::{EXIT_HANGUP, EXIT_TERMINAL};

    const CP_UTF8: u32 = 65001;

    /// Never return from the handler of `CTRL_CLOSE_EVENT`.
    static STUBBORN: AtomicBool = AtomicBool::new(false);
    /// Print a marker for the control events.
    static REPORT: AtomicBool = AtomicBool::new(false);

    /// The console as an output, written with plain `WriteFile` so that it receives exactly
    /// the bytes given (Rust's `Stdout` would re-encode them as UTF-16), with VT processing
    /// on and UTF-8 as the output code page: what a VT-emitting program sets up first.
    pub(crate) struct Out {
        handle: HANDLE,
        file: ManuallyDrop<File>,
    }

    impl Out {
        pub(crate) fn open() -> Option<Out> {
            let out = Out::attach()?;
            let mode = CONSOLE_MODE(console_mode(out.handle)?) | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            // SAFETY: the handle is open; the calls have no other preconditions.
            unsafe {
                SetConsoleMode(out.handle, mode).ok()?;
                SetConsoleOutputCP(CP_UTF8).ok()?;
            }
            Some(out)
        }

        /// The console output as it is, without changing any mode.
        fn attach() -> Option<Out> {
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

        pub(crate) fn write(&self, bytes: &[u8]) -> bool {
            (&*self.file).write_all(bytes).is_ok()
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

        fn report_size(&self) -> bool {
            match self.size() {
                Some((cols, rows)) => super::line(self, &format!("<<SIZE {cols}x{rows}>>")),
                None => false,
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

    /// The console as an input, in raw mode: no line editing, no echo, and Ctrl-C as a
    /// character. Characters are read as UTF-16 and handed out as UTF-8.
    pub(crate) struct Input {
        handle: HANDLE,
        /// A high surrogate whose low half has not been read yet.
        high_surrogate: Option<u16>,
    }

    impl Input {
        pub(crate) fn raw() -> Option<Input> {
            let handle = stdin_handle()?;
            let mode = console_mode(handle)?
                & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT).0;
            // SAFETY: `handle` is the open console input handle.
            unsafe { SetConsoleMode(handle, CONSOLE_MODE(mode)) }.ok()?;
            Some(Input { handle, high_surrogate: None })
        }

        /// Appends the input that is available, waiting for at least one character. Returns
        /// `false` at the end of the input or on an error.
        pub(crate) fn read(&mut self, into: &mut Vec<u8>) -> bool {
            let mut units = [0u16; 2048];
            let mut count = 0u32;
            // SAFETY: the handle is open; the buffer is writable for `units.len()` UTF-16
            // units and `count` is a valid out-pointer.
            let read = unsafe {
                ReadConsoleW(
                    self.handle,
                    units.as_mut_ptr().cast(),
                    units.len() as u32,
                    &mut count,
                    None,
                )
            };
            if read.is_err() || count == 0 {
                return false;
            }
            let mut text: Vec<u16> = self.high_surrogate.take().into_iter().collect();
            text.extend_from_slice(&units[..count as usize]);
            if let Some(&last) = text.last()
                && (0xD800..0xDC00).contains(&last)
            {
                self.high_surrogate = text.pop();
            }
            for decoded in char::decode_utf16(text) {
                let character = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
                into.extend_from_slice(character.encode_utf8(&mut [0u8; 4]).as_bytes());
            }
            true
        }
    }

    /// Console control handler. Windows runs it on a thread of its own.
    unsafe extern "system" fn on_ctrl(ctrl: u32) -> BOOL {
        let report = REPORT.load(Ordering::SeqCst);
        if ctrl == CTRL_C_EVENT {
            if report && let Some(out) = Out::attach() {
                super::line(&out, "<<INTERRUPT>>");
            }
        } else if ctrl == CTRL_CLOSE_EVENT {
            if STUBBORN.load(Ordering::SeqCst) {
                // Windows ends the process about five seconds into this handler.
                super::sleep_forever();
            }
            if report {
                if let Some(out) = Out::attach() {
                    super::line(&out, "<<HANGUP>>");
                }
                std::process::exit(EXIT_HANGUP);
            }
        }
        // Handled: Ctrl-C does not end the process; after a close event Windows terminates it
        // as soon as the handler returns.
        true.into()
    }

    /// Whether handle `name` (a decimal handle value) is an open pipe here; `None` if `name`
    /// is not a number.
    pub(crate) fn is_open_pipe(name: &str) -> Option<bool> {
        use windows::Win32::Foundation::GetHandleInformation;
        use windows::Win32::System::Pipes::GetNamedPipeInfo;
        let value: usize = name.parse().ok()?;
        let handle = HANDLE(value as *mut core::ffi::c_void);
        let mut flags = 0u32;
        // SAFETY: an arbitrary value is allowed: the call fails for one that is not an open
        // handle in this process. `flags` is a valid out-pointer.
        if unsafe { GetHandleInformation(handle, &mut flags) }.is_err() {
            return Some(false);
        }
        // Succeeds for both ends of an anonymous pipe (their access rights suffice) and fails
        // for every other kind of handle. SAFETY: the handle is open (checked just above);
        // every out-pointer is optional and omitted.
        Some(unsafe { GetNamedPipeInfo(handle, None, None, None, None) }.is_ok())
    }

    /// Whether handle `name` is open and inheritable here; `None` if it is not an open handle.
    pub(crate) fn inheritable(name: &str) -> Option<bool> {
        use windows::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        let value: usize = name.parse().ok()?;
        let mut flags = 0u32;
        // SAFETY: any value may be asked about; the call fails for one that is not an open
        // handle. `flags` is a valid out-pointer.
        unsafe { GetHandleInformation(HANDLE(value as *mut core::ffi::c_void), &mut flags) }
            .ok()?;
        Some(flags & HANDLE_FLAG_INHERIT.0 != 0)
    }

    /// Ignores Ctrl-C from now on (the process's "ignore Ctrl-C" attribute).
    pub(crate) fn ignore_interrupts() -> bool {
        // SAFETY: a null handler with `add = true` only sets that attribute of this process.
        unsafe { SetConsoleCtrlHandler(None, true) }.is_ok()
    }

    /// Takes ownership of the inherited handle `name`, if it is an open pipe.
    pub(crate) fn take_pipe(name: &str) -> Option<File> {
        if !is_open_pipe(name)? {
            return None;
        }
        let value: usize = name.parse().ok()?;
        // SAFETY: the handle is open, was inherited for this program, and nothing else in
        // this process uses it.
        Some(unsafe { File::from_raw_handle(value as *mut core::ffi::c_void) })
    }

    /// `stubborn`: never return from the handler of the close event. `report`: print a marker
    /// for Ctrl-C and for a close event that is not ignored (and exit with `EXIT_HANGUP`
    /// after that one). Resizes are reported by `watch`.
    pub(crate) fn install_handlers(stubborn: bool, report: bool) -> bool {
        STUBBORN.store(stubborn, Ordering::SeqCst);
        REPORT.store(report, Ordering::SeqCst);
        // SAFETY: `on_ctrl` has the required signature and stays valid for the process's life.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), true) }.is_ok()
    }

    pub(crate) fn watch(out: &Out) -> i32 {
        let Some(input) = stdin_handle() else { return EXIT_TERMINAL };
        let Some(mode) = console_mode(input) else { return EXIT_TERMINAL };
        // Processed input stays on: Ctrl-C is a control event, not a key.
        // SAFETY: `input` is the open console input handle.
        if unsafe { SetConsoleMode(input, CONSOLE_MODE(mode) | ENABLE_WINDOW_INPUT) }.is_err() {
            return EXIT_TERMINAL;
        }
        if !out.report_size() || !super::line(out, "<<READY>>") {
            return EXIT_TERMINAL;
        }
        let mut records = [INPUT_RECORD::default(); 32];
        loop {
            let mut count = 0u32;
            // SAFETY: `input` is open; `records` and `count` are valid for writes.
            if unsafe { ReadConsoleInputW(input, &mut records, &mut count) }.is_err() {
                return EXIT_TERMINAL;
            }
            for record in &records[..count as usize] {
                match u32::from(record.EventType) {
                    KEY_EVENT => {
                        // SAFETY: EventType says the union holds a key event.
                        let key = unsafe { record.Event.KeyEvent };
                        // SAFETY: every bit pattern is a valid u16.
                        let unit = unsafe { key.uChar.UnicodeChar };
                        if key.bKeyDown.as_bool() && unit == u16::from(b'q') {
                            super::line(out, "<<QUIT>>");
                            return 0;
                        }
                    }
                    WINDOW_BUFFER_SIZE_EVENT => {
                        out.report_size();
                    }
                    _ => {}
                }
            }
        }
    }
}
