//! Keys through the pseudoterminal to real programs (spec §5.5, §4.6, §3.5; ADR-105).
//!
//! Not a contract test of the adapter: the session host's input path end to end. The
//! pseudoterminal's output, ConPTY's start-up sequence first, is fed to an emulator
//! (`console-terminal`), key events are encoded with the emulator's modes at that moment
//! (`console_terminal::input`), written to the pseudoterminal, and the program reports what it
//! read. On Windows the program is the fidelity fixture reading console input records (a
//! console-API reader) or reading VT input with `ReadFile`, through the pinned ConPTY; on POSIX
//! it is the contract fixture reading its terminal in raw mode. The cases are those of the E1
//! `input-keys` record (`docs/progress/spikes/E1.md` §5): Ctrl+Space, AltGr characters, arrows
//! after DECCKM, Ctrl+C as a key, and keys not on the console host's layout.

use std::io::Write;
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use console_domain::input::{Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use console_pty::{PtyBackend, PtySize, SpawnSpec};
use console_terminal::input::{encode_focus, encode_key, encode_text};
use console_terminal::{DefaultEmulator, Modes, ScreenOptions};

use crate::support::{Session, base_env, printable, start_spec};

/// A program in a pseudoterminal, and the emulator that follows its output.
struct Keyboard {
    session: Session,
    emulator: DefaultEmulator,
    /// Bytes of the output fed to the emulator.
    fed: usize,
    noise_fed: bool,
}

impl Keyboard {
    fn start(backend: &PtyBackend, program: std::ffi::OsString, args: &[String]) -> Keyboard {
        let spec = SpawnSpec {
            program,
            args: args.iter().map(Into::into).collect(),
            cwd: None,
            env: base_env(),
            size: PtySize::new(200, 50),
        };
        let session = start_spec(backend, &spec);
        let emulator = DefaultEmulator::new(200, 50, ScreenOptions::default()).unwrap();
        Keyboard { session, emulator, fed: 0, noise_fed: false }
    }

    /// The emulator's modes after everything the program wrote so far, the transport's
    /// start-up sequence first, as the session host feeds them; its replies go back.
    fn modes(&mut self) -> Modes {
        if !self.noise_fed {
            let noise = self.session.out.noise();
            self.noise_fed = !noise.is_empty();
            self.emulator.feed_all(&noise);
        }
        let out = self.session.out.snapshot();
        self.emulator.feed_all(&out[self.fed..]);
        self.fed = out.len();
        drop(self.emulator.take_output());
        let replies = self.emulator.take_replies();
        self.write(&replies);
        self.emulator.modes()
    }

    fn write(&mut self, bytes: &[u8]) {
        self.session.input.write_all(bytes).expect("write input");
        self.session.input.flush().expect("flush input");
    }

    /// Encodes `event` with the current modes and writes it; returns the bytes.
    fn key(&mut self, event: &KeyEvent) -> Vec<u8> {
        let modes = self.modes();
        let mut bytes = Vec::new();
        encode_key(event, &modes, &mut bytes);
        self.write(&bytes);
        bytes
    }

    /// A press and a release of `event`; returns the bytes written.
    fn tap(&mut self, event: &KeyEvent) -> Vec<u8> {
        let mut bytes = self.key(event);
        bytes.extend(self.key(&KeyEvent { action: KeyAction::Release, ..event.clone() }));
        bytes
    }

    /// Ends the program: closing the terminal ends it (and, on Windows, the output only ends
    /// once the pseudoconsole is closed); kill is the backstop.
    fn end(self) {
        self.session.pty.terminate().expect("close the terminal");
        if !self.session.out.wait_end(Duration::from_secs(15)) {
            self.session.pty.kill().expect("kill the program");
            assert!(self.session.out.wait_end(Duration::from_secs(15)), "the output ends");
        }
    }
}

/// What the fidelity fixture reports (Windows).
#[cfg(windows)]
impl Keyboard {
    fn len(&self) -> usize {
        self.session.out.snapshot().len()
    }

    /// The `<<…>>` reports of the program from byte `from` on that start with `kind`.
    fn reports(&self, from: usize, kind: &str) -> Vec<String> {
        let out = self.session.out.snapshot();
        let text = String::from_utf8_lossy(&out[from.min(out.len())..]).into_owned();
        text.split("<<")
            .skip(1)
            .filter_map(|part| part.split_once(">>").map(|(report, _)| report.to_owned()))
            .filter(|report| report.starts_with(kind))
            .collect()
    }

    /// Waits until at least `count` reports of `kind` arrived from `from` on, and a little
    /// longer for any that should not, then returns them.
    fn wait_reports(&self, from: usize, kind: &str, count: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.reports(from, kind).len() < count && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        self.reports(from, kind)
    }
}

#[cfg(windows)]
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn event(key: Key, modifiers: Modifiers, text: &str, physical: Option<u16>) -> KeyEvent {
    KeyEvent {
        key,
        action: KeyAction::Press,
        modifiers,
        text: text.into(),
        physical,
        shifted: None,
        windows_vk: None,
    }
}

fn named(key: NamedKey, modifiers: Modifiers) -> KeyEvent {
    event(Key::Named(key), modifiers, "", None)
}

/// The E1 `input-keys` cases, as a client sends them, with the bytes a program reading raw VT
/// input gets: the legacy encoding, which the pinned console host also produces from the
/// records (E1: "the same VT bytes either way").
fn e1_keys() -> Vec<(&'static str, KeyEvent, &'static [u8])> {
    let none = Modifiers::empty();
    let (shift, ctrl, alt) = (Modifiers::SHIFT_LEFT, Modifiers::CTRL_LEFT, Modifiers::ALT_LEFT);
    vec![
        ("a", event(Key::Char('a'), none, "a", Some(0x04)), b"a"),
        ("Shift+a", event(Key::Char('a'), shift, "A", Some(0x04)), b"A"),
        ("Enter", named(NamedKey::Enter, none), b"\r"),
        ("Esc", named(NamedKey::Escape, none), b"\x1b"),
        ("Backspace", named(NamedKey::Backspace, none), b"\x7f"),
        ("Tab", named(NamedKey::Tab, none), b"\t"),
        ("Shift+Tab", named(NamedKey::Tab, shift), b"\x1b[Z"),
        ("Up", named(NamedKey::Up, none), b"\x1b[A"),
        ("Ctrl+Up", named(NamedKey::Up, ctrl), b"\x1b[1;5A"),
        ("F1", event(Key::Function(1), none, "", None), b"\x1bOP"),
        ("F5", event(Key::Function(5), none, "", None), b"\x1b[15~"),
        ("Delete", named(NamedKey::Delete, none), b"\x1b[3~"),
        ("Ctrl+Space", event(Key::Char(' '), ctrl, "", Some(0x2C)), b"\x00"),
        ("Alt+a", event(Key::Char('a'), alt, "", Some(0x04)), b"\x1ba"),
        ("Ctrl+a", event(Key::Char('a'), ctrl, "", Some(0x04)), b"\x01"),
        ("Ctrl+C", event(Key::Char('c'), ctrl, "", Some(0x06)), b"\x03"),
        ("AltGr+q (German @)", event(Key::Char('q'), Modifiers::ALT_GRAPH, "@", Some(0x14)), b"@"),
        (
            "\u{e9} (French layout)",
            event(Key::Char('\u{e9}'), none, "\u{e9}", Some(0x1F)),
            "\u{e9}".as_bytes(),
        ),
    ]
}

#[cfg(windows)]
mod conpty {
    use super::*;

    /// The records a console-API reader sees for the E1 keys: the key down and up, exactly as
    /// the E1 suite sent them as a terminal in win32-input-mode would (without the records of
    /// Shift, Control, and Alt, which are not keys of the contract; AltGr's are added).
    fn e1_records() -> Vec<(&'static str, &'static str)> {
        vec![
            ("a", "vk=65 sc=30 uc=97 cs=0x0"),
            ("Shift+a", "vk=65 sc=30 uc=65 cs=0x10"),
            ("Enter", "vk=13 sc=28 uc=13 cs=0x0"),
            ("Esc", "vk=27 sc=1 uc=27 cs=0x0"),
            ("Backspace", "vk=8 sc=14 uc=8 cs=0x0"),
            ("Tab", "vk=9 sc=15 uc=9 cs=0x0"),
            ("Shift+Tab", "vk=9 sc=15 uc=9 cs=0x10"),
            ("Up", "vk=38 sc=72 uc=0 cs=0x100"),
            ("Ctrl+Up", "vk=38 sc=72 uc=0 cs=0x108"),
            ("F1", "vk=112 sc=59 uc=0 cs=0x0"),
            ("F5", "vk=116 sc=63 uc=0 cs=0x0"),
            ("Delete", "vk=46 sc=83 uc=0 cs=0x100"),
            ("Ctrl+Space", "vk=32 sc=57 uc=32 cs=0x8"),
            ("Alt+a", "vk=65 sc=30 uc=97 cs=0x2"),
            ("Ctrl+a", "vk=65 sc=30 uc=1 cs=0x8"),
            ("Ctrl+C", "vk=67 sc=46 uc=3 cs=0x8"),
            ("AltGr+q (German @)", "vk=81 sc=16 uc=64 cs=0x9"),
            ("\u{e9} (French layout)", "vk=50 sc=3 uc=233 cs=0x0"),
        ]
    }

    fn fixture() -> std::ffi::OsString {
        std::ffi::OsString::from(env!("CARGO_BIN_EXE_fidelity-fixture"))
    }

    /// The fidelity fixture with UTF-8 code pages, the input mode and report of `reader`, the
    /// bytes `program_writes` written first, then `<<READY>>`.
    fn reader(backend: &PtyBackend, reader: &[&str], program_writes: &[u8]) -> Keyboard {
        let mut args: Vec<String> = ["ocp:65001", "icp:65001"].map(String::from).to_vec();
        args.extend(reader.iter().map(|step| (*step).to_owned()));
        if !program_writes.is_empty() {
            args.push(format!("w:{}", hex(program_writes)));
        }
        args.push(format!("w:{}", hex(b"<<READY>>")));
        args.push("hold".to_owned());
        let keyboard = Keyboard::start(backend, fixture(), &args);
        keyboard.session.out.expect("<<READY>>");
        keyboard
    }

    /// Spec §5.5, ADR-105: the pinned console host asks for win32-input-mode when it starts;
    /// a console-API program then reads the records the encoder built, which carry what plain
    /// VT loses (Ctrl+Space, AltGr, keys not on the host's layout), and Ctrl+C is a key.
    #[test]
    fn a_console_api_reader_sees_the_keys_of_the_users_keyboard() {
        let Some(backend) = crate::support::backend() else { return };
        let mut keyboard = reader(&backend, &["in:raw", "rk"], b"");
        let modes = keyboard.modes();
        assert!(modes.win32_input, "the pinned console host asked for win32-input-mode");
        assert!(modes.focus_events, "and for focus reports");
        let records = e1_records();
        let mut failures = Vec::new();
        for ((name, key, _), (record_name, fields)) in e1_keys().into_iter().zip(records) {
            assert_eq!(name, record_name);
            let from = keyboard.len();
            let sent = keyboard.tap(&key);
            let mut expected =
                vec![format!("KEY d=1 {fields} rc=1"), format!("KEY d=0 {fields} rc=1")];
            if key.modifiers.contains(Modifiers::ALT_GRAPH) {
                // AltGr's own key events around the key, as E1 sent them.
                expected.insert(0, "KEY d=1 vk=18 sc=56 uc=0 cs=0x109 rc=1".to_owned());
                expected.insert(0, "KEY d=1 vk=17 sc=29 uc=0 cs=0x8 rc=1".to_owned());
                expected.push("KEY d=0 vk=18 sc=56 uc=0 cs=0x0 rc=1".to_owned());
                expected.push("KEY d=0 vk=17 sc=29 uc=0 cs=0x0 rc=1".to_owned());
            }
            let seen = keyboard.wait_reports(from, "KEY ", expected.len());
            if seen != expected {
                failures.push(format!(
                    "{name}: sent `{}`, the program read {seen:?}, expected {expected:?}",
                    printable(&sent)
                ));
            }
        }
        // Focus reports, which the console host asked for, arrive as focus records.
        let from = keyboard.len();
        let modes = keyboard.modes();
        let mut focus = Vec::new();
        assert!(encode_focus(true, &modes, &mut focus) && encode_focus(false, &modes, &mut focus));
        keyboard.write(&focus);
        let seen = keyboard.wait_reports(from, "EV focus", 2);
        if seen != ["EV focus set=1", "EV focus set=0"] {
            failures.push(format!("focus: the program read {seen:?}"));
        }
        keyboard.end();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The bytes a program reading VT input got from `from` on (its `ReadFile` reports).
    fn vt_read(keyboard: &Keyboard, from: usize, expected: usize) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let read = |keyboard: &Keyboard| -> Vec<u8> {
            keyboard
                .reports(from, "RF ")
                .iter()
                .filter_map(|report| report.strip_prefix("RF "))
                .flat_map(|hex| crate::support::decode_hex(hex).unwrap_or_default())
                .collect()
        };
        while read(keyboard).len() < expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        read(keyboard)
    }

    /// A program reading VT input gets, from the same records, the VT bytes of its own modes:
    /// the console host encodes them (E1 §5).
    #[test]
    fn a_vt_input_reader_gets_the_keys_as_vt() {
        let Some(backend) = crate::support::backend() else { return };
        let mut keyboard = reader(&backend, &["in:vt", "rf"], b"");
        assert!(keyboard.modes().win32_input);
        let mut failures = Vec::new();
        for (name, key, expected) in e1_keys() {
            let from = keyboard.len();
            let sent = keyboard.tap(&key);
            let read = vt_read(&keyboard, from, expected.len());
            if read != expected {
                failures.push(format!(
                    "{name}: sent `{}`, the program read `{}`, expected `{}`",
                    printable(&sent),
                    printable(&read),
                    printable(expected)
                ));
            }
        }
        // Committed text and a bracketed paste are plain bytes (ADR-105).
        let from = keyboard.len();
        let mut text = Vec::new();
        encode_text("日本", &keyboard.modes(), &mut text);
        keyboard.write(&text);
        let read = vt_read(&keyboard, from, text.len());
        if read != text {
            failures.push(format!("text: the program read `{}`", printable(&read)));
        }
        keyboard.end();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Up after the program set application cursor keys (DECCKM) arrives as `ESC O A`; and
    /// once a program pushed kitty flags, kitty-encoded keys reach it exactly (ADR-105).
    #[test]
    fn the_programs_own_modes_reach_it() {
        let Some(backend) = crate::support::backend() else { return };
        let up = named(NamedKey::Up, Modifiers::empty());
        let mut keyboard = reader(&backend, &["in:vt", "rf"], b"\x1b[?1h");
        assert!(keyboard.modes().app_cursor, "DECCKM reached the emulator");
        let from = keyboard.len();
        keyboard.tap(&up);
        let read = vt_read(&keyboard, from, 3);
        keyboard.end();
        assert_eq!(printable(&read), printable(b"\x1bOA"), "Up after DECCKM");

        let mut keyboard = reader(&backend, &["in:vt", "rf"], b"\x1b[>1u");
        assert_eq!(keyboard.modes().kitty_keyboard, 1, "the kitty push reached the emulator");
        let mut failures = Vec::new();
        for (key, expected) in [
            (event(Key::Char('a'), Modifiers::CTRL_LEFT, "", Some(0x04)), &b"\x1b[97;5u"[..]),
            (named(NamedKey::Escape, Modifiers::empty()), b"\x1b[27u"),
            (named(NamedKey::Enter, Modifiers::SHIFT_LEFT), b"\x1b[13;2u"),
        ] {
            let from = keyboard.len();
            let sent = keyboard.tap(&key);
            assert_eq!(sent, expected, "plain kitty bytes, no records");
            let read = vt_read(&keyboard, from, expected.len());
            if read != expected {
                failures.push(format!("{key:?}: the program read `{}`", printable(&read)));
            }
        }
        keyboard.end();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

#[cfg(unix)]
mod posix {
    use super::*;

    /// The contract fixture reading its terminal in raw mode (`echo-input`), started by `sh`
    /// after `program_writes` went to the terminal.
    fn raw_reader(backend: &PtyBackend, program_writes: &[u8]) -> Keyboard {
        let octal: String = program_writes.iter().map(|byte| format!("\\{byte:03o}")).collect();
        let script = format!("printf '{octal}'; exec \"$0\" echo-input");
        let fixture = crate::support::fixture().into_string().expect("a UTF-8 path");
        let args = ["-c".to_owned(), script, fixture];
        let keyboard = Keyboard::start(backend, "/bin/sh".into(), &args);
        keyboard.session.out.expect("<<READY>>");
        keyboard
    }

    /// Types `<<END>>` and returns what the fixture read before it.
    fn read_all(mut keyboard: Keyboard) -> Vec<u8> {
        let mut end = Vec::new();
        encode_text("<<END>>", &keyboard.modes(), &mut end);
        keyboard.write(&end);
        let read = keyboard.session.out.report("IN");
        keyboard.end();
        read
    }

    /// A raw-mode reader gets exactly the bytes encoded for the E1 keys: the terminal passes
    /// them through, Ctrl+C included.
    #[test]
    fn a_raw_mode_reader_gets_the_e1_keys() {
        let backend = crate::support::backend().expect("the POSIX pty");
        let mut keyboard = raw_reader(&backend, b"");
        let mut expected = Vec::new();
        for (name, key, bytes) in e1_keys() {
            let sent = keyboard.tap(&key);
            assert_eq!(printable(&sent), printable(bytes), "{name}");
            expected.extend_from_slice(bytes);
        }
        assert_eq!(printable(&read_all(keyboard)), printable(&expected));
    }

    /// The modes the program set reach the encoder through the emulator: application cursor
    /// keys, modifyOtherKeys, focus reports, bracketed paste.
    #[test]
    fn a_raw_mode_reader_gets_keys_in_its_own_modes() {
        let backend = crate::support::backend().expect("the POSIX pty");
        let modes = b"\x1b[?1h\x1b[>4;2m\x1b[?1004h\x1b[?2004h";
        let mut keyboard = raw_reader(&backend, modes);
        let current = keyboard.modes();
        assert!(current.app_cursor && current.focus_events && current.bracketed_paste);
        assert_eq!(current.modify_other_keys, 2);
        let mut sent = keyboard.tap(&named(NamedKey::Up, Modifiers::empty()));
        sent.extend(keyboard.tap(&event(Key::Char('c'), Modifiers::CTRL_LEFT, "", Some(0x06))));
        let modes = keyboard.modes();
        let mut focus = Vec::new();
        encode_focus(true, &modes, &mut focus);
        keyboard.write(&focus);
        sent.extend(focus);
        let mut paste = Vec::new();
        let mut encoder = console_terminal::input::Paste::new();
        let part =
            console_domain::input::PastePart { text: "one\ntwo".into(), first: true, last: true };
        encoder.part(&part, &modes, &mut paste);
        keyboard.write(&paste);
        sent.extend(paste);
        let expected: &[u8] = b"\x1bOA\x1b[27;5;99~\x1b[I\x1b[200~one\rtwo\x1b[201~";
        assert_eq!(printable(&sent), printable(expected));
        assert_eq!(printable(&read_all(keyboard)), printable(expected));
    }
}
