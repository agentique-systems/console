use proptest::prelude::*;

use super::*;

fn hello() -> Hello {
    Hello {
        version: VERSION,
        build: build_id(),
        uid: 1000,
        user: b"ada".to_vec(),
        home: b"/home/ada".to_vec(),
        shell: b"/usr/bin/zsh".to_vec(),
        env: vec![
            (b"PATH".to_vec(), b"/usr/bin:/bin".to_vec()),
            (b"LANG".to_vec(), b"C.UTF-8".to_vec()),
        ],
        channel: Some(ChannelFds { from_host: 5, to_host: 8 }),
        files_dir: Some(b"/run/user/1000/console/s-1/files/".to_vec()),
        crop_endpoint: Some(b"/run/user/1000/console/crop-abc".to_vec()),
        directory_note: Some(b"/tmp/console-1000 belongs to another user".to_vec()),
    }
}

fn spawn() -> Spawn {
    Spawn {
        program: b"/bin/bash".to_vec(),
        args: vec![b"--rcfile".to_vec(), b"/x/kernel.bash".to_vec(), b"-i".to_vec()],
        env: vec![(b"TERM".to_vec(), b"xterm-256color".to_vec())],
        cwd: Some(b"/home/ada/src".to_vec()),
        cols: 120,
        rows: 40,
        files: vec![SpawnFile { path: b"zsh/.zshrc".to_vec(), contents: b"echo hi\n".to_vec() }],
        channel: true,
        user: Some(b"ada".to_vec()),
        crop_token: Some(vec![7; 32]),
        cli: Some(Box::new(CliLink {
            name: b"console-cli-0.1.0-x86_64-0011223344556677".to_vec(),
            sha256: [9; 32],
        })),
    }
}

fn every_to_host() -> Vec<ToHost> {
    vec![
        ToHost::Hello(hello()),
        ToHost::Hello(Hello {
            channel: None,
            files_dir: None,
            crop_endpoint: None,
            directory_note: None,
            ..hello()
        }),
        ToHost::Refused(Refusal::Root),
        ToHost::Refused(Refusal::NoUser),
        ToHost::Spawned { pid: 4242 },
        ToHost::SpawnFailed(SpawnFailure::ProgramNotFound),
        ToHost::SpawnFailed(SpawnFailure::WrongUser),
        ToHost::PtyOutput(b"\x1b[1mhi\x1b[0m\r\n".to_vec()),
        ToHost::PtyEnd,
        ToHost::ChannelOutput(b"hello k0 bash\n".to_vec()),
        ToHost::ChannelEnd,
        ToHost::Exited(ExitStatus::Code(-3)),
        ToHost::Exited(ExitStatus::Signaled(9)),
        ToHost::Exited(ExitStatus::Unknown),
        ToHost::Credit { stream: Stream::Pty, bytes: PTY_INPUT_WINDOW },
        ToHost::Credit { stream: Stream::Crop(3), bytes: 1 },
        ToHost::CropOpen { conn: 3, pid: Some(77) },
        ToHost::CropOpen { conn: 4, pid: None },
        ToHost::CropData { conn: 3, data: b"token\n{}".to_vec() },
        ToHost::CropClose { conn: 3 },
        ToHost::Translated { req: 9, result: Translation::Path(b"/mnt/c/x".to_vec()) },
        ToHost::Translated { req: 9, result: Translation::None },
        ToHost::Translated { req: 9, result: Translation::Failed },
    ]
}

fn every_to_agent() -> Vec<ToAgent> {
    vec![
        ToAgent::Spawn(spawn()),
        ToAgent::Spawn(Spawn { cwd: None, user: None, crop_token: None, files: vec![], ..spawn() }),
        ToAgent::PtyInput(b"ls\r".to_vec()),
        ToAgent::ChannelInput(b"run 1 abc ls\n".to_vec()),
        ToAgent::CloseChannel,
        ToAgent::Resize { cols: 1, rows: MAX_CELLS },
        ToAgent::Signal(Signal::Interrupt),
        ToAgent::Signal(Signal::Terminate),
        ToAgent::Signal(Signal::Kill),
        ToAgent::Credit { stream: Stream::Pty, bytes: PTY_OUTPUT_WINDOW },
        ToAgent::Credit { stream: Stream::Channel, bytes: 1 },
        ToAgent::CropData { conn: 1, data: vec![0; MAX_DATA] },
        ToAgent::CropClose { conn: 1 },
        ToAgent::Translate { req: 1, to: Direction::ToLinux, path: br"C:\x".to_vec() },
        ToAgent::Translate { req: 3, to: Direction::ToLinux, path: br"\\server\share".to_vec() },
        ToAgent::Translate { req: 2, to: Direction::ToWindows, path: b"/home/ada".to_vec() },
    ]
}

fn frame_parts(frame: &[u8]) -> (u8, Vec<u8>) {
    read_frame(&mut &frame[..]).expect("a frame").expect("not the end")
}

#[test]
fn every_message_survives_a_round_trip() {
    for message in every_to_host() {
        let frame = message.encode().expect("encodes");
        let (tag, payload) = frame_parts(&frame);
        assert_eq!(ToHost::decode(tag, &payload).expect("decodes"), message);
        assert_eq!(ToHost::read_from(&mut &frame[..]).unwrap(), Some(message));
    }
    for message in every_to_agent() {
        let frame = message.encode().expect("encodes");
        let (tag, payload) = frame_parts(&frame);
        assert_eq!(ToAgent::decode(tag, &payload).expect("decodes"), message);
    }
}

#[test]
fn a_frame_type_of_the_other_direction_is_unknown() {
    let frame = ToAgent::Signal(Signal::Kill).encode().unwrap();
    let (tag, payload) = frame_parts(&frame);
    assert!(matches!(ToHost::decode(tag, &payload), Err(A1Error::UnknownType(_))));
    let frame = ToHost::PtyEnd.encode().unwrap();
    let (tag, payload) = frame_parts(&frame);
    assert!(matches!(ToAgent::decode(tag, &payload), Err(A1Error::UnknownType(_))));
}

#[test]
fn values_over_their_bounds_are_never_sent() {
    let refused = |message: ToHost| assert!(message.encode().is_err(), "{message:?}");
    refused(ToHost::PtyOutput(Vec::new()));
    refused(ToHost::PtyOutput(vec![1; MAX_DATA + 1]));
    refused(ToHost::Credit { stream: Stream::Pty, bytes: 0 });
    refused(ToHost::Credit { stream: Stream::Pty, bytes: PTY_INPUT_WINDOW + 1 });
    refused(ToHost::Hello(Hello { files_dir: Some(b"relative/".to_vec()), ..hello() }));
    refused(ToHost::Hello(Hello { env: vec![(b"A=B".to_vec(), b"x".to_vec())], ..hello() }));
    refused(ToHost::Hello(Hello { user: b"a\0b".to_vec(), ..hello() }));
    // A directory note is printable ASCII of at most `MAX_NOTE` bytes.
    for note in
        [&b"\x1b[2Jnot private"[..], "é".as_bytes(), b"a\nb", b"\x7f", &[b'n'; MAX_NOTE + 1]]
    {
        refused(ToHost::Hello(Hello { directory_note: Some(note.to_vec()), ..hello() }));
    }
    let refused = |message: ToAgent| assert!(message.encode().is_err(), "{message:?}");
    refused(ToAgent::Resize { cols: 0, rows: 24 });
    refused(ToAgent::Resize { cols: 80, rows: MAX_CELLS + 1 });
    refused(ToAgent::Spawn(Spawn { program: Vec::new(), ..spawn() }));
    refused(ToAgent::Spawn(Spawn { cwd: Some(b"tmp".to_vec()), ..spawn() }));
    refused(ToAgent::Spawn(Spawn { crop_token: Some(vec![1; 8]), ..spawn() }));
    // The CLI's name is a plain file name of the install directory (spec §9.2, ADR-116 §3).
    for name in [&b""[..], b"../console", b"a/b", b".hidden", b"-x", b"a b", b"a\0b"] {
        let cli = Some(Box::new(CliLink { name: name.to_vec(), sha256: [1; 32] }));
        refused(ToAgent::Spawn(Spawn { cli, ..spawn() }));
    }
    refused(ToAgent::Spawn(Spawn { args: vec![b"a".to_vec(); MAX_ARGS + 1], ..spawn() }));
    refused(ToAgent::Spawn(Spawn {
        env: vec![(b"X".to_vec(), vec![b'v'; MAX_FILE]); 16],
        ..spawn()
    }));
    for path in ["", "/etc/passwd", "../x", "a/../b", "a//b", "./a", "a/"] {
        let file = SpawnFile { path: path.as_bytes().to_vec(), contents: Vec::new() };
        refused(ToAgent::Spawn(Spawn { files: vec![file], ..spawn() }));
    }
    refused(ToAgent::Translate { req: 1, to: Direction::ToLinux, path: b"-u".to_vec() });
    refused(ToAgent::Translate { req: 1, to: Direction::ToLinux, path: b"/home/x".to_vec() });
    refused(ToAgent::Translate { req: 1, to: Direction::ToWindows, path: br"C:\x".to_vec() });
    refused(ToAgent::Translate { req: 1, to: Direction::ToLinux, path: b"x:".to_vec() });
    refused(ToAgent::Credit { stream: Stream::Pty, bytes: PTY_OUTPUT_WINDOW + 1 });
}

/// Review: the directory note is untrusted text; a decoded hello carries printable ASCII only,
/// and the agent makes its note so.
#[test]
fn a_directory_note_is_printable_ascii_or_the_hello_is_refused() {
    let frame = ToHost::Hello(Hello { directory_note: Some(b"QQQ-note".to_vec()), ..hello() })
        .encode()
        .unwrap();
    let at = frame.windows(3).position(|window| window == b"QQQ").unwrap();
    for bad in [0x1b, 0x07, b'\n', 0xc3, 0x7f] {
        let mut changed = frame.clone();
        changed[at] = bad;
        let (tag, payload) = frame_parts(&changed);
        assert!(matches!(ToHost::decode(tag, &payload), Err(A1Error::Malformed(_))), "{bad:#x}");
    }
    // The build ID, which the host logs when it is not its own, likewise.
    let frame = ToHost::Hello(Hello { build: "QQQ-build".into(), ..hello() }).encode().unwrap();
    let at = frame.windows(3).position(|window| window == b"QQQ").unwrap();
    for bad in [0x1b, b'\n', 0x9b] {
        let mut changed = frame.clone();
        changed[at] = bad;
        let (tag, payload) = frame_parts(&changed);
        assert!(matches!(ToHost::decode(tag, &payload), Err(A1Error::Malformed(_))), "{bad:#x}");
    }
    assert!(ToHost::Hello(Hello { build: "a\u{1b}[2J".into(), ..hello() }).encode().is_err());
    let note = note_text(&format!("\u{1b}[31m/home/\u{e9}{}", "x".repeat(400)));
    assert_eq!(note.len(), MAX_NOTE);
    assert!(note.starts_with(b"?[31m/home/??x"), "{:?}", String::from_utf8_lossy(&note));
}

#[test]
fn frames_over_the_limit_are_refused_before_they_are_read() {
    let mut stream = Vec::new();
    stream.extend_from_slice(&u32::try_from(MAX_FRAME + 1).unwrap().to_le_bytes());
    // Nothing follows: a reader that tried to fill the frame would report truncation instead.
    assert!(matches!(read_frame(&mut &stream[..]), Err(A1Error::TooLarge(_))));
    let empty = 0u32.to_le_bytes();
    assert!(matches!(read_frame(&mut &empty[..]), Err(A1Error::Malformed(_))));
}

#[test]
fn the_end_of_the_stream_between_frames_is_not_an_error() {
    let mut stream: &[u8] = &[];
    assert!(read_frame(&mut stream).unwrap().is_none());
    let frame = ToHost::PtyEnd.encode().unwrap();
    let mut stream = &frame[..];
    assert_eq!(ToHost::read_from(&mut stream).unwrap(), Some(ToHost::PtyEnd));
    assert_eq!(ToHost::read_from(&mut stream).unwrap(), None);
}

#[test]
fn the_preamble_is_checked() {
    read_preamble(&mut &AGENT_PREAMBLE[..], &AGENT_PREAMBLE).unwrap();
    assert!(matches!(
        read_preamble(&mut &HOST_PREAMBLE[..], &AGENT_PREAMBLE),
        Err(A1Error::BadPreamble)
    ));
    // What `wsl.exe` prints when the distribution does not exist, in UTF-16.
    let message: Vec<u8> =
        "There is no distribution".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(matches!(read_preamble(&mut &message[..], &AGENT_PREAMBLE), Err(A1Error::BadPreamble)));
    assert!(matches!(
        read_preamble(&mut &AGENT_PREAMBLE[..3], &AGENT_PREAMBLE),
        Err(A1Error::Truncated)
    ));
    // A text-mode translation of `\n` to `\r\n` breaks it.
    let translated = b"\x89A-1\r\r\n\x1a";
    assert!(matches!(
        read_preamble(&mut &translated[..], &AGENT_PREAMBLE),
        Err(A1Error::BadPreamble)
    ));
}

#[test]
fn a_credit_window_never_lets_more_than_the_window_out() {
    let mut window = CreditWindow::new(100);
    assert_eq!(window.take(60), 60);
    assert_eq!(window.take(60), 40);
    assert_eq!(window.take(1), 0);
    window.grant(30).unwrap();
    assert_eq!(window.available(), 30);
    window.grant(70).unwrap();
    assert!(window.grant(1).is_err(), "credit beyond what was taken");
}

#[test]
fn an_inflow_refuses_data_beyond_the_window_and_returns_credit_in_batches() {
    let mut inflow = Inflow::new(64);
    inflow.received(40).unwrap();
    assert!(inflow.received(25).is_err(), "more than the window in flight");
    assert_eq!(inflow.consumed(10), None, "less than a quarter, and not drained");
    assert_eq!(inflow.consumed(10), Some(20));
    assert_eq!(inflow.buffered(), 20);
    inflow.received(44).unwrap();
    assert_eq!(inflow.buffered(), 64);
    assert_eq!(inflow.consumed(64), Some(64), "drained: everything goes back");
    assert_eq!(inflow.buffered(), 0);
    // Consuming more than is there returns no more than arrived.
    inflow.received(3).unwrap();
    assert_eq!(inflow.consumed(100), Some(3));
}

fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..max)
}

fn text(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(1u8..=255, 1..max)
}

fn arbitrary_to_host() -> impl Strategy<Value = ToHost> {
    prop_oneof![
        (
            text(64),
            text(64),
            proptest::collection::vec(
                (text(16).prop_filter("name", |n| !n.contains(&b'=')), text(64)),
                0..8
            )
        )
            .prop_map(|(user, shell, env)| ToHost::Hello(Hello {
                user,
                shell,
                env,
                ..hello()
            })),
        text(MAX_DATA).prop_map(ToHost::PtyOutput),
        text(512).prop_map(ToHost::ChannelOutput),
        (any::<u32>(), text(512)).prop_map(|(conn, data)| ToHost::CropData { conn, data }),
        (any::<i32>(), 0u8..3).prop_map(|(value, kind)| ToHost::Exited(match kind {
            0 => ExitStatus::Code(value),
            1 => ExitStatus::Signaled(value),
            _ => ExitStatus::Unknown,
        })),
        (any::<u32>(), text(256))
            .prop_map(|(req, path)| ToHost::Translated { req, result: Translation::Path(path) }),
        (1u32..=PTY_INPUT_WINDOW).prop_map(|bytes| ToHost::Credit { stream: Stream::Pty, bytes }),
    ]
}

fn arbitrary_to_agent() -> impl Strategy<Value = ToAgent> {
    prop_oneof![
        (text(64), proptest::collection::vec(text(32), 0..8), 1u16..=MAX_CELLS, 1u16..=MAX_CELLS)
            .prop_map(|(program, args, cols, rows)| ToAgent::Spawn(Spawn {
                program,
                args,
                cols,
                rows,
                ..spawn()
            })),
        text(MAX_DATA).prop_map(ToAgent::PtyInput),
        (1u16..=MAX_CELLS, 1u16..=MAX_CELLS)
            .prop_map(|(cols, rows)| ToAgent::Resize { cols, rows }),
        (
            any::<u32>(),
            text(128).prop_map(|mut path| {
                path.insert(0, b'/');
                path
            })
        )
            .prop_map(|(req, path)| ToAgent::Translate {
                req,
                to: Direction::ToWindows,
                path
            }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn valid_messages_round_trip(to_host in arbitrary_to_host(), to_agent in arbitrary_to_agent()) {
        let frame = to_host.encode().unwrap();
        prop_assert_eq!(ToHost::read_from(&mut &frame[..]).unwrap(), Some(to_host));
        let frame = to_agent.encode().unwrap();
        prop_assert_eq!(ToAgent::read_from(&mut &frame[..]).unwrap(), Some(to_agent));
    }

    /// Any bytes at all: decoding never panics, and what decodes encodes to the same frame.
    #[test]
    fn random_frames_never_panic(tag in any::<u8>(), payload in bytes(2048)) {
        if let Ok(message) = ToHost::decode(tag, &payload) {
            let frame = message.encode().unwrap();
            prop_assert_eq!(&frame_parts(&frame).1, &payload);
        }
        if let Ok(message) = ToAgent::decode(tag, &payload) {
            let frame = message.encode().unwrap();
            prop_assert_eq!(&frame_parts(&frame).1, &payload);
        }
    }

    /// A random stream of bytes read as frames ends with an error or the end, never a panic.
    #[test]
    fn random_streams_never_panic(stream in bytes(4096)) {
        let mut input = &stream[..];
        for _ in 0..64 {
            match ToHost::read_from(&mut input) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let mut input = &stream[..];
        for _ in 0..64 {
            match ToAgent::read_from(&mut input) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }

    /// Every proper prefix of a valid frame is an error (truncated or cut short), never a
    /// message and never a panic.
    #[test]
    fn truncated_frames_are_errors(to_host in arbitrary_to_host(), to_agent in arbitrary_to_agent(), cut in any::<prop::sample::Index>()) {
        let frame = to_host.encode().unwrap();
        let at = cut.index(frame.len() - 1) + 1;
        if at < frame.len() {
            prop_assert!(ToHost::read_from(&mut &frame[..at]).is_err());
            // A payload cut short inside a well-formed frame is refused too.
            let (tag, payload) = frame_parts(&frame);
            if !payload.is_empty() {
                let short = &payload[..cut.index(payload.len())];
                prop_assert!(ToHost::decode(tag, short).is_err());
            }
        }
        let frame = to_agent.encode().unwrap();
        let at = cut.index(frame.len() - 1) + 1;
        if at < frame.len() {
            prop_assert!(ToAgent::read_from(&mut &frame[..at]).is_err());
        }
    }
}
