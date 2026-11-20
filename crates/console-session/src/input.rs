//! Input events into bytes for the pseudoterminal (spec §4.6, §5.5, §12.2; ADR-105).
//!
//! Keys, committed text, mouse, and focus events are encoded by the key encoder of
//! `console-terminal` ([`console_terminal::input`]) with the terminal's modes **as of the
//! moment the event is encoded**: the caller passes [`console_terminal::Emulator::modes`] then,
//! never a copy taken earlier, so a mode the program set in output fed before is in effect
//! (application cursor and keypad keys, modifyOtherKeys, the kitty keyboard flags, mouse
//! tracking and encoding, focus reports, bracketed paste, and the console host's
//! win32-input-mode).
//!
//! **Pastes** (spec §4.6, §12.2): the parts of one paste are one text
//! ([`console_terminal::input::Paste`]): control characters other than tab and line breaks
//! are removed (which also removes every `ESC`, so the text can never contain the
//! bracketed-paste end marker), line breaks (`\n`, `\r\n`, `\r`) are sent as one CR each, also
//! when `\r` and `\n` arrive in different parts, and the paste is wrapped in one bracketed-paste
//! start and end when the program had enabled them (mode 2004) when the first part arrived.
//! Pastes are plain bytes also under win32-input-mode (ADR-105).

use console_domain::input::InputEvent;
use console_terminal::Modes;
use console_terminal::input::{self, Paste};

/// Encodes input events for one kernel session's pseudoterminal. Holds the state of an open
/// paste across its parts.
#[derive(Debug, Clone, Default)]
pub struct InputEncoder {
    paste: Paste,
}

impl InputEncoder {
    /// A new encoder with no paste open.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes `event` writes to the pseudoterminal, encoded with the terminal's current
    /// `modes` (spec §5.5). Empty when the event writes nothing in these modes (a key release
    /// without the kitty protocol, a mouse event without mouse tracking, focus without focus
    /// reports).
    #[must_use]
    pub fn encode(&mut self, event: &InputEvent, modes: &Modes) -> Vec<u8> {
        let mut out = Vec::new();
        match event {
            InputEvent::Key(key) => {
                input::encode_key(key, modes, &mut out);
            }
            InputEvent::Text(text) => {
                input::encode_text(text, modes, &mut out);
            }
            InputEvent::Paste(part) => self.paste.part(part, modes, &mut out),
            InputEvent::Mouse(mouse) => {
                input::encode_mouse(mouse, modes, &mut out);
            }
            InputEvent::Focus(gained) => {
                input::encode_focus(*gained, modes, &mut out);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use console_domain::env::ExecEnv;
    use console_domain::ids::{KernelSessionId, RunId};
    use console_domain::input::{
        Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent, NamedKey,
        PastePart,
    };
    use console_domain::kernel::{KernelLevel, LaunchSpec, TerminalSize};
    use console_domain::time::Timestamp;
    use console_protocol::Channel;
    use console_protocol::common::codec;
    use console_protocol::frame::HEADER_LEN;
    use console_protocol::host::{HostCommand, pb};
    use console_terminal::{DefaultEmulator, ScreenOptions};
    use consoled::hosts::{DaemonIdentity, Link};
    use prost::Message;

    use super::*;
    use crate::{Action, Engine};

    fn part(text: &str, first: bool, last: bool) -> InputEvent {
        InputEvent::Paste(PastePart { text: text.into(), first, last })
    }

    fn key(key: Key, modifiers: Modifiers, text: &str) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key,
            action: KeyAction::Press,
            modifiers,
            text: text.into(),
            physical: None,
            shifted: None,
            windows_vk: None,
        })
    }

    fn named(named: NamedKey, modifiers: Modifiers) -> InputEvent {
        key(Key::Named(named), modifiers, "")
    }

    fn release(event: InputEvent) -> InputEvent {
        match event {
            InputEvent::Key(key) => InputEvent::Key(KeyEvent { action: KeyAction::Release, ..key }),
            other => other,
        }
    }

    fn wheel(button: MouseButton) -> InputEvent {
        InputEvent::Mouse(MouseEvent {
            action: MouseAction::Press,
            button: Some(button),
            col: 4,
            row: 2,
            modifiers: Modifiers::empty(),
        })
    }

    /// The terminal after a program wrote `output`, and an encoder.
    fn terminal(output: &[u8]) -> (DefaultEmulator, InputEncoder) {
        let mut emulator = DefaultEmulator::new(80, 24, ScreenOptions::default()).unwrap();
        emulator.feed_all(output);
        (emulator, InputEncoder::new())
    }

    #[test]
    fn keys_follow_the_modes_the_program_set() {
        let ctrl_c = key(Key::Char('c'), Modifiers::CTRL_LEFT, "");
        let up = named(NamedKey::Up, Modifiers::empty());
        let (mut emulator, mut encoder) = terminal(b"");
        let mut send = |emulator: &DefaultEmulator, event: &InputEvent| {
            encoder.encode(event, &emulator.modes())
        };
        assert_eq!(send(&emulator, &key(Key::Char('a'), Modifiers::empty(), "a")), b"a");
        assert_eq!(send(&emulator, &ctrl_c), b"\x03");
        assert_eq!(send(&emulator, &up), b"\x1b[A");
        assert!(send(&emulator, &release(up.clone())).is_empty());
        // Application cursor keys (DECCKM), as vim and less set them.
        emulator.feed_all(b"\x1b[?1h");
        assert_eq!(send(&emulator, &up), b"\x1bOA");
        // modifyOtherKeys level 2 (vim's `CSI > 4 ; 2 m`), then reset.
        emulator.feed_all(b"\x1b[>4;2m");
        assert_eq!(send(&emulator, &ctrl_c), b"\x1b[27;5;99~");
        emulator.feed_all(b"\x1b[>4m");
        assert_eq!(send(&emulator, &ctrl_c), b"\x03");
        // The kitty keyboard protocol: pushed flags, and the stack popped again.
        emulator.feed_all(b"\x1b[>1u");
        assert_eq!(send(&emulator, &ctrl_c), b"\x1b[99;5u");
        emulator.feed_all(b"\x1b[>11u");
        assert_eq!(send(&emulator, &release(ctrl_c.clone())), b"\x1b[99;5:3u");
        emulator.feed_all(b"\x1b[<2u");
        assert_eq!(send(&emulator, &ctrl_c), b"\x03");
        // Committed text is plain UTF-8, unless the program asked for all keys with their text.
        assert_eq!(send(&emulator, &InputEvent::Text("日本".into())), "日本".as_bytes());
        emulator.feed_all(b"\x1b[>24u");
        assert_eq!(send(&emulator, &InputEvent::Text("日本".into())), b"\x1b[0;;26085:26412u");
    }

    #[test]
    fn the_console_hosts_request_switches_keys_to_win32_records() {
        // The pinned ConPTY's start-up sequence (ADR-105, ADR-111): win32-input-mode and focus
        // reports on, and a DA1 query, which the emulator answers.
        let (mut emulator, mut encoder) = terminal(b"\x1b[1t\x1b[c\x1b[?1004h\x1b[?9001h");
        assert!(!emulator.take_replies().is_empty(), "the start-up DA1 is answered");
        let modes = emulator.modes();
        assert!(modes.win32_input && modes.focus_events);
        let ctrl_c = key(Key::Char('c'), Modifiers::CTRL_LEFT, "");
        assert_eq!(encoder.encode(&ctrl_c, &modes), b"\x1b[67;46;3;1;8;1_");
        assert_eq!(encoder.encode(&release(ctrl_c), &modes), b"\x1b[67;46;3;0;8;1_");
        let space = key(Key::Char(' '), Modifiers::CTRL_LEFT, "");
        assert_eq!(encoder.encode(&space, &modes), b"\x1b[32;57;32;1;8;1_");
        assert_eq!(encoder.encode(&InputEvent::Focus(true), &modes), b"\x1b[I");
        // Pastes and committed text stay plain bytes.
        emulator.feed_all(b"\x1b[?2004h");
        let modes = emulator.modes();
        assert_eq!(encoder.encode(&part("a\nb", true, true), &modes), b"\x1b[200~a\rb\x1b[201~");
        assert_eq!(encoder.encode(&InputEvent::Text("é".into()), &modes), "é".as_bytes());
        // A program that pushed kitty flags gets kitty bytes, not records.
        emulator.feed_all(b"\x1b[>1u");
        let modes = emulator.modes();
        let ctrl_a = key(Key::Char('a'), Modifiers::CTRL_LEFT, "");
        assert_eq!(encoder.encode(&ctrl_a, &modes), b"\x1b[97;5u");
        // The console host takes its request back when it closes.
        emulator.feed_all(b"\x1b[<u\x1b[?1004l\x1b[?9001l");
        let modes = emulator.modes();
        assert_eq!(encoder.encode(&ctrl_a, &modes), b"\x01");
        assert!(encoder.encode(&InputEvent::Focus(false), &modes).is_empty());
    }

    #[test]
    fn modes_persist_across_runs() {
        let (mut emulator, mut encoder) = terminal(b"\x1b[?9001h\x1b[>4;1m\x1b[?1h");
        drop(emulator.finish_run());
        let modes = emulator.modes();
        assert!(modes.win32_input && modes.app_cursor);
        assert_eq!(modes.modify_other_keys, 1);
        let up = named(NamedKey::Up, Modifiers::empty());
        assert_eq!(encoder.encode(&up, &modes), b"\x1b[38;72;0;1;256;1_");
    }

    #[test]
    fn mouse_follows_tracking_and_alternate_scroll() {
        let click = InputEvent::Mouse(MouseEvent {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            col: 9,
            row: 4,
            modifiers: Modifiers::empty(),
        });
        let (mut emulator, mut encoder) = terminal(b"");
        assert!(encoder.encode(&click, &emulator.modes()).is_empty(), "no tracking");
        assert!(encoder.encode(&wheel(MouseButton::WheelUp), &emulator.modes()).is_empty());
        emulator.feed_all(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(encoder.encode(&click, &emulator.modes()), b"\x1b[<0;10;5M");
        // On the alternate screen without tracking, the wheel is the cursor keys (1007).
        emulator.feed_all(b"\x1b[?1000l\x1b[?1049h\x1b[?1007h");
        assert_eq!(encoder.encode(&wheel(MouseButton::WheelUp), &emulator.modes()), b"\x1b[A");
        emulator.feed_all(b"\x1b[?1h");
        assert_eq!(encoder.encode(&wheel(MouseButton::WheelDown), &emulator.modes()), b"\x1bOB");
        emulator.feed_all(b"\x1b[?1007l");
        assert!(encoder.encode(&wheel(MouseButton::WheelUp), &emulator.modes()).is_empty());
    }

    #[test]
    fn a_paste_is_sanitized_and_bracketed_as_one_text() {
        let (mut emulator, mut encoder) = terminal(b"\x1b[?2004h");
        let mut out = encoder.encode(&part("one\r", true, false), &emulator.modes());
        // The mode at the first part decides.
        emulator.feed_all(b"\x1b[?2004l");
        let modes = emulator.modes();
        // CR and LF in different parts are one line break; ESC sequences lose their ESC.
        out.extend(encoder.encode(&part("\ntwo\x1b[201~\x07\tx\n", false, false), &modes));
        out.extend(encoder.encode(&part("three\r\rfour", false, true), &modes));
        assert_eq!(out, b"\x1b[200~one\rtwo[201~\tx\rthree\r\rfour\x1b[201~");
        // Nothing is open afterwards.
        assert_eq!(encoder.encode(&part("a\nb", true, true), &modes), b"a\rb");
    }

    #[test]
    fn a_new_paste_closes_one_left_open_and_an_ending_part_closes_an_abandoned_one() {
        let (emulator, mut encoder) = terminal(b"\x1b[?2004h");
        let modes = emulator.modes();
        assert_eq!(encoder.encode(&part("a", true, false), &modes), b"\x1b[200~a");
        assert_eq!(encoder.encode(&part("b", true, false), &modes), b"\x1b[201~\x1b[200~b");
        assert_eq!(encoder.encode(&part("", false, true), &modes), b"\x1b[201~");
        // A paste of nothing but controls sends no empty bracket.
        assert!(encoder.encode(&part("\x1b\x07", true, true), &modes).is_empty());
    }

    // --- through the engine -------------------------------------------------------------

    /// One engine with a Raw-level kernel whose program wrote `output`, and the daemon's
    /// [`Link`], connected in memory.
    struct Host {
        engine: Engine<console_terminal::DefaultScreen>,
        link: Link,
        run: RunId,
        written: Vec<u8>,
    }

    const AT: Timestamp = Timestamp(1_700_000_000_000);

    impl Host {
        fn start(output: &[u8]) -> Host {
            let session = KernelSessionId::new();
            let channel = Channel::new("t-input").unwrap();
            let identity = DaemonIdentity::new("test-daemon", channel.clone());
            let mut host = Host {
                engine: Engine::new(session, channel, "test-host"),
                link: Link::new(identity, Some(session)),
                run: RunId::new(),
                written: Vec::new(),
            };
            let (hello, len) = Self::decoded(&host.engine.hello());
            assert!(host.link.receive(hello, len).unwrap().is_none());
            let answer = host.link.poll_message().expect("the daemon answers the hello");
            host.engine.hello_answered(answer).unwrap();
            host.pump();
            host.link.resume(0).unwrap();
            let launch = LaunchSpec {
                env: ExecEnv::Host,
                program: "/kernel".into(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Raw,
            };
            let size = TerminalSize::new(80, 24).unwrap();
            host.link
                .command(&HostCommand::Launch { launch, size, raw_run: Some(host.run) })
                .unwrap();
            host.pump();
            assert_eq!(host.engine.pty_output(output, AT), output.len());
            host.pump();
            host
        }

        fn decoded(frame: &crate::Frame) -> (pb::HostMessage, u64) {
            let mut buf = BytesMut::from(&frame[..]);
            let message = codec().decode::<pb::HostMessage>(&mut buf).unwrap().expect("a frame");
            (message, (frame.len() - HEADER_LEN) as u64)
        }

        /// Moves messages and carries out actions until nothing moves.
        fn pump(&mut self) {
            loop {
                let mut moved = false;
                while let Some(frame) = self.engine.poll_message() {
                    let (message, len) = Self::decoded(&frame);
                    self.link.receive(message, len).expect("the host keeps the protocol");
                    moved = true;
                }
                while let Some(message) = self.link.poll_message() {
                    let len = message.encoded_len() as u64;
                    self.engine.receive(message, len, AT).expect("the daemon keeps the protocol");
                    moved = true;
                }
                while let Some(action) = self.engine.poll_action() {
                    match action {
                        Action::Spawn { .. } => self.engine.spawned(AT, None),
                        Action::Write { bytes, credit } => {
                            self.written.extend_from_slice(&bytes);
                            if let Some(credit) = credit {
                                self.engine.written(credit);
                            }
                        }
                        _ => {}
                    }
                    moved = true;
                }
                if !moved {
                    return;
                }
            }
        }

        /// The program writes `output`.
        fn output(&mut self, output: &[u8]) {
            assert_eq!(self.engine.pty_output(output, AT), output.len());
            self.pump();
        }

        /// The daemon sends `event`; returns the bytes the engine wrote for it.
        fn send(&mut self, event: InputEvent) -> Vec<u8> {
            let before = self.written.len();
            self.link.input(self.run, event).unwrap();
            self.pump();
            self.written[before..].to_vec()
        }
    }

    #[test]
    fn the_engine_writes_keys_encoded_with_the_modes_of_the_output_before_them() {
        let mut host = Host::start(b"");
        let up = named(NamedKey::Up, Modifiers::empty());
        let ctrl_c = key(Key::Char('c'), Modifiers::CTRL_LEFT, "");
        assert_eq!(host.send(up.clone()), b"\x1b[A");
        assert_eq!(host.send(ctrl_c.clone()), b"\x03", "Ctrl-C in a live cell is a key (§3.5)");
        host.output(b"\x1b[?1h\x1b[>4;2m");
        assert_eq!(host.send(up.clone()), b"\x1bOA");
        assert_eq!(host.send(ctrl_c.clone()), b"\x1b[27;5;99~");
        assert!(host.send(release(up)).is_empty());
        host.output(b"\x1b[?1004h\x1b[?1002h\x1b[?1006h");
        assert_eq!(host.send(InputEvent::Focus(false)), b"\x1b[O");
        let drag = InputEvent::Mouse(MouseEvent {
            action: MouseAction::Move,
            button: Some(MouseButton::Left),
            col: 0,
            row: 0,
            modifiers: Modifiers::SHIFT_LEFT,
        });
        assert_eq!(host.send(drag), b"\x1b[<36;1;1M");
    }

    #[test]
    fn the_engine_writes_win32_records_once_the_console_host_asked_for_them() {
        let mut host = Host::start(b"\x1b[1t\x1b[c\x1b[?1004h\x1b[?9001h");
        assert!(!host.written.is_empty(), "the console host's DA1 query is answered");
        // E1 `input-keys` cases (docs/progress/spikes/E1.md §5).
        // AltGr: its own key events (left Control, right Alt) around the key.
        let altgr_q = key(Key::Char('q'), Modifiers::ALT_GRAPH, "@");
        assert_eq!(
            host.send(altgr_q.clone()),
            b"\x1b[17;29;0;1;8;1_\x1b[18;56;0;1;265;1_\x1b[81;16;64;1;9;1_"
        );
        assert_eq!(
            host.send(release(altgr_q)),
            b"\x1b[81;16;64;0;9;1_\x1b[18;56;0;0;0;1_\x1b[17;29;0;0;0;1_"
        );
        let ctrl_space = key(Key::Char(' '), Modifiers::CTRL_LEFT, "");
        assert_eq!(host.send(ctrl_space), b"\x1b[32;57;32;1;8;1_");
        let e_acute = InputEvent::Key(KeyEvent {
            key: Key::Char('é'),
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: "é".into(),
            physical: Some(0x1F),
            shifted: None,
            windows_vk: None,
        });
        assert_eq!(host.send(e_acute), b"\x1b[50;3;233;1;0;1_");
        // A program in VT-input mode sets DECCKM: the record stays the same, the console host
        // encodes Up for it (ESC O A).
        host.output(b"\x1b[?1h");
        assert_eq!(host.send(named(NamedKey::Up, Modifiers::empty())), b"\x1b[38;72;0;1;256;1_");
    }
}
