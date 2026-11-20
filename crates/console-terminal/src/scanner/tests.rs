//! Tests for the marker pre-scanner (spec §5.3 invariants, §5.4 rules 4–5).

use proptest::prelude::*;

use super::*;

/// A scanned event with adjacent VT chunks merged, so that results can be compared across
/// different splits of the same stream.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Vt(Vec<u8>),
    M(Marker),
}

fn push_vt(out: &mut Vec<Ev>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Some(Ev::Vt(last)) = out.last_mut() {
        last.extend_from_slice(bytes);
    } else {
        out.push(Ev::Vt(bytes.to_vec()));
    }
}

/// Collects the chunks of one feed.
///
/// Every marker must be preceded by a chunk of its own that holds the single `CAN` standing in
/// for the removed sequence. That is asserted here for every test, and the `CAN` is left out
/// of the collected events, so that expectations read like the input stream.
fn collect(out: &mut Vec<Ev>, feed: Feed<'_>) {
    let chunks: Vec<Chunk<'_>> = feed.collect();
    for (index, chunk) in chunks.iter().enumerate() {
        match chunk {
            Chunk::Vt(bytes) => {
                assert!(!bytes.is_empty(), "the scanner never yields an empty VT chunk");
                let stands_in =
                    *bytes == [CAN] && matches!(chunks.get(index + 1), Some(Chunk::Marker(_)));
                if !stands_in {
                    push_vt(out, bytes);
                }
            }
            Chunk::Marker(marker) => {
                assert!(
                    index > 0 && chunks[index - 1] == Chunk::Vt(&[CAN]),
                    "no CAN chunk before {marker:?}"
                );
                out.push(Ev::M(marker.clone()));
            }
        }
    }
}

/// Feeds `parts` in order, then ends the stream.
fn scan_parts(scanner: &mut MarkerScanner, parts: &[&[u8]]) -> Vec<Ev> {
    let bound = scanner.max_buffered();
    let mut out = Vec::new();
    for part in parts {
        collect(&mut out, scanner.feed(part));
        assert!(scanner.buffered() <= bound, "held {} bytes, bound {bound}", scanner.buffered());
    }
    let tail = scanner.finish();
    match tail.oversized {
        Some(marker) => {
            // The CAN that stands in for the dropped sequence comes first.
            assert_eq!(tail.vt.first(), Some(&CAN), "no CAN in the tail of {marker:?}");
            out.push(Ev::M(marker));
            push_vt(&mut out, &tail.vt[1..]);
        }
        None => push_vt(&mut out, &tail.vt),
    }
    out
}

fn scan(input: &[u8]) -> Vec<Ev> {
    scan_parts(&mut MarkerScanner::default(), &[input])
}

fn vt(text: &str) -> Ev {
    Ev::Vt(text.as_bytes().to_vec())
}

fn osc133(kind: Osc133Kind, params: &str) -> Ev {
    Ev::M(Marker::Osc133 { kind, params: params.to_owned() })
}

// ---------------------------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------------------------

#[test]
fn plain_bytes_pass_through_untouched() {
    assert_eq!(scan(b""), vec![]);
    assert_eq!(scan(b"hello\r\nworld"), vec![vt("hello\r\nworld")]);
    let binary: Vec<u8> = (0u8..=255).filter(|b| *b != ESC).collect();
    assert_eq!(scan(&binary), vec![Ev::Vt(binary.clone())]);
}

#[test]
fn osc133_prompt_lifecycle_at_exact_positions() {
    let input = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07";
    assert_eq!(
        scan(input),
        vec![
            osc133(Osc133Kind::PromptStart, ""),
            vt("$ "),
            osc133(Osc133Kind::InputStart, ""),
            vt("ls\r\n"),
            osc133(Osc133Kind::OutputStart, ""),
            vt("out\r\n"),
            osc133(Osc133Kind::CommandEnd, "0"),
        ]
    );
}

#[test]
fn osc133_d_with_and_without_exit_code_and_aid() {
    /// Input, expected parameters, expected exit code, expected `aid`.
    type Case<'a> = (&'a [u8], &'a str, Option<i32>, Option<&'a str>);
    let cases: [Case<'_>; 6] = [
        (b"\x1b]133;D\x07", "", None, None),
        (b"\x1b]133;D;0\x07", "0", Some(0), None),
        (b"\x1b]133;D;127\x1b\\", "127", Some(127), None),
        (b"\x1b]133;D;1;aid=4711\x07", "1;aid=4711", Some(1), Some("4711")),
        (b"\x1b]133;D;aid=9\x07", "aid=9", None, Some("9")),
        (b"\x1b]133;D;-1;err=x;aid=3\x1b\\", "-1;err=x;aid=3", Some(-1), Some("3")),
    ];
    for (input, params, exit, aid) in cases {
        let events = scan(input);
        assert_eq!(events, vec![osc133(Osc133Kind::CommandEnd, params)], "{input:?}");
        let Ev::M(marker) = &events[0] else { unreachable!() };
        assert_eq!(marker.exit_code(), exit, "{input:?}");
        assert_eq!(marker.param("aid"), aid, "{input:?}");
    }
}

#[test]
fn osc133_a_b_c_with_aid_and_options() {
    let events = scan(b"\x1b]133;A;aid=12;cl=m\x07\x1b]133;B;aid=12\x1b\\\x1b]133;C;aid=12\x07");
    assert_eq!(
        events,
        vec![
            osc133(Osc133Kind::PromptStart, "aid=12;cl=m"),
            osc133(Osc133Kind::InputStart, "aid=12"),
            osc133(Osc133Kind::OutputStart, "aid=12"),
        ]
    );
    let Ev::M(marker) = &events[0] else { unreachable!() };
    assert_eq!(marker.param("aid"), Some("12"));
    assert_eq!(marker.param("cl"), Some("m"));
    assert_eq!(marker.param("k"), None);
    // An exit code is never inferred for anything but D (spec §5.4 rule 6).
    assert_eq!(marker.exit_code(), None);
}

#[test]
fn osc133_other_kinds_and_malformed_payloads() {
    assert_eq!(scan(b"\x1b]133;N;aid=1\x07"), vec![osc133(Osc133Kind::Other('N'), "aid=1")]);
    assert_eq!(scan(b"\x1b]133;P;k=i\x07"), vec![osc133(Osc133Kind::Other('P'), "k=i")]);
    // No kind letter, or a kind that is not a single letter: reported, never guessed.
    let malformed: [(&[u8], &str); 5] = [
        (b"\x1b]133;\x07", ""),
        (b"\x1b]133\x07", ""),
        (b"\x1b]133\x1b\\", ""),
        (b"\x1b]133;AB\x07", "AB"),
        (b"\x1b]133;1;A\x07", "1;A"),
    ];
    for (input, payload) in malformed {
        assert_eq!(
            scan(input),
            vec![Ev::M(Marker::Osc { number: 133, payload: payload.to_owned() })],
            "{input:?}"
        );
    }
}

#[test]
fn osc7_with_bel_and_st() {
    let uri = "file://host/home/user/My%20Dir";
    for terminator in ["\x07", "\x1b\\"] {
        let input = format!("a\x1b]7;{uri}{terminator}b");
        assert_eq!(
            scan(input.as_bytes()),
            vec![vt("a"), Ev::M(Marker::Osc7 { uri: uri.to_owned() }), vt("b")]
        );
    }
    assert_eq!(scan(b"\x1b]7\x07"), vec![Ev::M(Marker::Osc7 { uri: String::new() })]);
}

#[test]
fn unknown_osc_passes_through_byte_for_byte() {
    for input in [
        &b"\x1b]0;window title\x07"[..],
        b"\x1b]2;title\x1b\\",
        b"\x1b]8;id=1;https://example.com\x1b\\link\x1b]8;;\x1b\\",
        b"\x1b]52;c;aGVsbG8=\x07",
        b"\x1b]1337;File=name=x:AAAA\x07",
        b"\x1b]13;rgb:00/00/00\x07",
        b"\x1b]1330;A\x07",
        b"\x1b]P0000000",
        b"\x1b];A\x07",
    ] {
        assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())], "{input:?}");
    }
}

/// ADR-102: the Console-private OSC 7711 is always handed to the caller with its payload
/// (`<nonce>;<verb>[;<arg>]…`), with either terminator. The scanner does not check the nonce.
#[test]
fn console_private_osc_is_intercepted_by_default() {
    assert_eq!(CONSOLE_OSC, 7711);
    let nonce = "000102030405060708090a0b0c0d0e0f";
    let input = format!(
        "a\x1b]7711;{nonce};H;pwsh;4242;1\x1b\\b\x1b]7711;{nonce};X;bHMgLWxh\x07c\x1b]7711;{nonce};E;\x1b\\"
    );
    let private = |payload: String| Ev::M(Marker::Osc { number: 7711, payload });
    assert_eq!(
        scan(input.as_bytes()),
        vec![
            vt("a"),
            private(format!("{nonce};H;pwsh;4242;1")),
            vt("b"),
            private(format!("{nonce};X;bHMgLWxh")),
            vt("c"),
            private(format!("{nonce};E;")),
        ]
    );
    // Neighbouring numbers are other terminals' sequences and pass through.
    for input in
        [&b"\x1b]7710;x\x07"[..], b"\x1b]7712;x\x07", b"\x1b]771;x\x07", b"\x1b]77110;x\x07"]
    {
        assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())], "{input:?}");
    }
    // The 4 KiB limit of ADR-102 applies.
    let over = format!("\x1b]7711;{nonce};X;{}\x07", "A".repeat(4096));
    assert_eq!(
        scan(over.as_bytes()),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Osc(7711), dropped: over.len() })]
    );
}

#[test]
fn extra_osc_numbers_are_intercepted_only_when_registered() {
    let input = b"x\x1b]633;E;ls\x07y\x1b]9;9;C:\\Users\x1b\\z";
    assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())]);

    let mut scanner = MarkerScanner::default().with_extra_osc(&[633, 9]);
    assert_eq!(
        scan_parts(&mut scanner, &[input]),
        vec![
            vt("x"),
            Ev::M(Marker::Osc { number: 633, payload: "E;ls".to_owned() }),
            vt("y"),
            Ev::M(Marker::Osc { number: 9, payload: "9;C:\\Users".to_owned() }),
            vt("z"),
        ]
    );
}

/// An OSC number with a limit of its own (an OSC 52 clipboard write) is intercepted with that
/// limit; other numbers keep theirs. A long sequence that spans feeds is held up to its limit,
/// and its memory is given back when it ends.
#[test]
fn an_osc_with_a_limit_of_its_own() {
    let mut scanner = MarkerScanner::default().with_osc_limit(52, 64 * 1024);
    let bound = 64 * 1024 + SCAN_OVERHEAD;
    assert_eq!(scanner.max_buffered(), bound);
    let long = "A".repeat(60 * 1024);
    let input = format!("a\x1b]52;c;{long}\x07b\x1b]7;{}\x07", "u".repeat(4097));
    let mut events = Vec::new();
    let mut held = 0;
    for part in input.as_bytes().chunks(1000) {
        collect(&mut events, scanner.feed(part));
        held = held.max(scanner.buffered());
        assert!(scanner.buffered() <= bound);
    }
    assert!(held > 50 * 1024, "the sequence was held across feeds: {held}");
    assert_eq!(
        events,
        vec![
            vt("a"),
            Ev::M(Marker::Osc { number: 52, payload: format!("c;{long}") }),
            vt("b"),
            Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 4097 + 5 }),
        ]
    );
    assert!(scanner.hold.capacity() <= HOLD_KEEP, "capacity {}", scanner.hold.capacity());

    let over = format!("\x1b]52;c;{}\x07ok", "A".repeat(64 * 1024));
    let mut events = Vec::new();
    for part in over.as_bytes().chunks(4096) {
        collect(&mut events, scanner.feed(part));
        assert!(scanner.buffered() <= bound);
    }
    assert_eq!(
        events,
        vec![
            Ev::M(Marker::Oversized { source: MarkerSource::Osc(52), dropped: over.len() - 2 }),
            vt("ok"),
        ]
    );
    assert!(scanner.hold.capacity() <= HOLD_KEEP, "capacity {}", scanner.hold.capacity());
    // Without the limit of its own, OSC 52 passes through to the library.
    assert_eq!(scan(b"\x1b]52;c;?\x07"), vec![Ev::Vt(b"\x1b]52;c;?\x07".to_vec())]);
}

#[test]
fn osc_number_edge_cases() {
    // Leading zeros still mean 133.
    assert_eq!(scan(b"\x1b]0133;A\x07"), vec![osc133(Osc133Kind::PromptStart, "")]);
    // Eleven digits and numbers over u32::MAX are not markers.
    for input in [&b"\x1b]00000000133;A\x07"[..], b"\x1b]4294967296;A\x07"] {
        assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())], "{input:?}");
    }
}

#[test]
fn apc_is_intercepted_with_st_only() {
    let input = b"a\x1b_Gf=100,a=T;AAAA\x1b\\b";
    assert_eq!(
        scan(input),
        vec![vt("a"), Ev::M(Marker::Apc { payload: b"Gf=100,a=T;AAAA".to_vec() }), vt("b")]
    );
    // BEL does not end an APC: it is payload.
    assert_eq!(
        scan(b"\x1b_a\x07b\x1b\\"),
        vec![Ev::M(Marker::Apc { payload: b"a\x07b".to_vec() })]
    );
    assert_eq!(scan(b"\x1b_\x1b\\"), vec![Ev::M(Marker::Apc { payload: Vec::new() })]);
    // Raw bytes are kept as they are.
    assert_eq!(scan(b"\x1b_\xff\x00\x1b\\"), vec![Ev::M(Marker::Apc { payload: vec![0xff, 0] })]);
}

#[test]
fn other_string_sequences_are_not_touched() {
    for input in [&b"\x1bPq#0;2;0;0;0\x1b\\"[..], b"\x1bXsos\x1b\\", b"\x1b^pm\x1b\\", b"\x1b[31m"]
    {
        assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())], "{input:?}");
    }
}

#[test]
fn marker_split_at_every_byte_boundary() {
    let streams: [&[u8]; 5] = [
        b"before\x1b]133;D;1;aid=7\x07after",
        b"before\x1b]133;C\x1b\\after",
        b"x\x1b]7;file://h/p\x1b\\y\x1b_Gi=1;QUJD\x1b\\z",
        b"\x1b]0;title\x07\x1b]133;A\x07\x1b[1m\x1b]133;B\x1b\\",
        b"\x1b\x1b]133;A\x07\x1b]133;B\x1b\x1b]133;C\x07",
    ];
    for stream in streams {
        let whole = scan(stream);
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            let split = scan_parts(&mut MarkerScanner::default(), &[a, b]);
            assert_eq!(split, whole, "cut at {cut} of {stream:?}");
        }
        for first in 0..=stream.len() {
            for second in first..=stream.len() {
                let parts = [&stream[..first], &stream[first..second], &stream[second..]];
                let split = scan_parts(&mut MarkerScanner::default(), &parts);
                assert_eq!(split, whole, "cuts at {first},{second} of {stream:?}");
            }
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(scan_parts(&mut MarkerScanner::default(), &bytes), whole, "{stream:?}");
    }
}

#[test]
fn payload_at_the_limit_is_accepted_and_one_over_is_dropped() {
    let limit = ScanLimits::default().max_osc_payload;
    assert_eq!(limit, 4096);

    let at_limit = format!("\x1b]7;{}\x07", "u".repeat(limit));
    assert_eq!(scan(at_limit.as_bytes()), vec![Ev::M(Marker::Osc7 { uri: "u".repeat(limit) })]);

    let over = format!("a\x1b]7;{}\x07b", "u".repeat(limit + 1));
    assert_eq!(
        scan(over.as_bytes()),
        vec![
            vt("a"),
            Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: over.len() - 2 }),
            vt("b"),
        ]
    );

    let over = format!("\x1b]133;D;{}\x1b\\tail", "9".repeat(limit));
    assert_eq!(
        scan(over.as_bytes()),
        vec![
            Ev::M(Marker::Oversized { source: MarkerSource::Osc(133), dropped: over.len() - 4 }),
            vt("tail"),
        ]
    );

    let apc_limit = ScanLimits::default().max_apc_payload;
    let over = format!("\x1b_{}\x1b\\ok", "G".repeat(apc_limit + 1));
    assert_eq!(
        scan(over.as_bytes()),
        vec![
            Ev::M(Marker::Oversized { source: MarkerSource::Apc, dropped: over.len() - 2 }),
            vt("ok"),
        ]
    );
}

#[test]
fn oversized_payload_is_not_buffered() {
    // 8 MiB of payload in 1 KiB feeds: the scanner must never hold more than its bound.
    let limits = ScanLimits::default();
    let bound = limits.max_apc_payload + SCAN_OVERHEAD;
    let mut scanner = MarkerScanner::new(limits);
    let mut events = Vec::new();
    let block = [b'x'; 1024];
    let total = 8 * 1024;

    collect(&mut events, scanner.feed(b"\x1b]133;D;"));
    for _ in 0..total {
        collect(&mut events, scanner.feed(&block));
        assert!(scanner.buffered() <= bound);
    }
    assert_eq!(scanner.buffered(), 0, "nothing is held while dropping");
    assert!(scanner.hold.capacity() <= 2 * bound, "capacity {}", scanner.hold.capacity());
    assert_eq!(events, vec![], "the report comes with the terminator");

    collect(&mut events, scanner.feed(b"\x07visible"));
    let dropped = 8 + total * 1024 + 1;
    assert_eq!(
        events,
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Osc(133), dropped }), vt("visible")]
    );
}

#[test]
fn oversized_sequence_ends_at_any_terminator_or_abort() {
    let mut scanner = MarkerScanner::new(ScanLimits { max_osc_payload: 4, max_apc_payload: 4 });
    // Aborted by CAN: the CAN is dropped with the sequence.
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b]7;123456\x18ok"]),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 11 }), vt("ok")]
    );
    // Cut short by an ESC that starts another sequence: that sequence is scanned normally.
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b]7;123456\x1b]133;A\x07"]),
        vec![
            Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 10 }),
            osc133(Osc133Kind::PromptStart, ""),
        ]
    );
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b_123456\x1b[1mx"]),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Apc, dropped: 8 }), vt("\x1b[1mx")]
    );
    // The same with the ESC at the end of one feed and the next byte in another.
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b_123456\x1b", b"[1mx"]),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Apc, dropped: 8 }), vt("\x1b[1mx")]
    );
    // Never terminated: reported at the end of the stream.
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b]7;123456", b"789"]),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 13 })]
    );
    assert_eq!(
        scan_parts(&mut scanner, &[b"\x1b]7;123456\x1b"]),
        vec![Ev::M(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 10 }), vt("\x1b")]
    );
}

#[test]
fn invalid_utf8_is_replaced_and_controls_are_stripped() {
    assert_eq!(
        scan(b"\x1b]7;file://h/\xff\xfe/x\x07"),
        vec![Ev::M(Marker::Osc7 { uri: "file://h/\u{fffd}\u{fffd}/x".to_owned() })]
    );
    // A truncated multi-byte character at the end of the payload.
    assert_eq!(
        scan(b"\x1b]7;ab\xe4\xb8\x07"),
        vec![Ev::M(Marker::Osc7 { uri: "ab\u{fffd}".to_owned() })]
    );
    // C0 controls, DEL, and C1 controls never reach the payload.
    assert_eq!(
        scan("\x1b]133;D;\r\n1\t2\x7f\u{9b}3\x00\x07".as_bytes()),
        vec![osc133(Osc133Kind::CommandEnd, "123")]
    );
    // Valid non-ASCII text is kept.
    assert_eq!(
        scan("\x1b]7;file://h/日本語\x07".as_bytes()),
        vec![Ev::M(Marker::Osc7 { uri: "file://h/日本語".to_owned() })]
    );
}

#[test]
fn unterminated_sequence_followed_by_normal_text() {
    // Like in any terminal, text after an unterminated OSC belongs to the OSC string until a
    // terminator or an abort arrives. It is never dropped: it reaches the VT stream.
    let input = b"\x1b]133;C then normal text\r\nmore";
    assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())]);

    // The next escape sequence ends the damage; the sequence after it is scanned normally.
    let input = b"\x1b]133;C lost\r\n\x1b]133;D;0\x07$ ";
    assert_eq!(
        scan(input),
        vec![vt("\x1b]133;C lost\r\n"), osc133(Osc133Kind::CommandEnd, "0"), vt("$ ")]
    );

    // CAN and SUB abort a sequence; the bytes stay in the VT stream.
    for abort in ["\x18", "\x1a"] {
        let input = format!("\x1b]133;A{abort}text\x1b_G{abort}more");
        assert_eq!(scan(input.as_bytes()), vec![Ev::Vt(input.clone().into_bytes())], "{abort:?}");
    }

    // A lone introducer at the end of the stream.
    for input in [&b"text\x1b"[..], b"text\x1b]", b"text\x1b]13", b"text\x1b_", b"\x1b]133;A\x1b"] {
        assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())], "{input:?}");
    }
}

#[test]
fn esc_inside_a_payload() {
    // ESC \ is ST.
    assert_eq!(scan(b"\x1b]133;A\x1b\\"), vec![osc133(Osc133Kind::PromptStart, "")]);
    // ESC followed by anything else cuts the sequence short: no marker, bytes kept.
    let input = b"\x1b]133;A\x1b[31mred";
    assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())]);
    // ESC ESC \: the first ESC cuts the OSC short, the second starts a plain `ESC \`.
    let input = b"\x1b]133;A\x1b\x1b\\x";
    assert_eq!(scan(input), vec![Ev::Vt(input.to_vec())]);
    // A marker right after a cut-short marker is still found.
    assert_eq!(
        scan(b"\x1b]133;A\x1b]133;B\x07"),
        vec![vt("\x1b]133;A"), osc133(Osc133Kind::InputStart, "")]
    );
    assert_eq!(
        scan(b"\x1b_Gabc\x1b_Gdef\x1b\\"),
        vec![vt("\x1b_Gabc"), Ev::M(Marker::Apc { payload: b"Gdef".to_vec() })]
    );
    // The ESC and the byte after it arrive in different feeds.
    let mut scanner = MarkerScanner::default();
    assert_eq!(
        scan_parts(&mut scanner, &[b"a\x1b]133;A\x1b", b"\\b"]),
        vec![vt("a"), osc133(Osc133Kind::PromptStart, ""), vt("b")]
    );
    assert_eq!(
        scan_parts(&mut scanner, &[b"a\x1b]133;A\x1b", b"[mb"]),
        vec![vt("a\x1b]133;A\x1b[mb")]
    );
    assert_eq!(
        scan_parts(&mut scanner, &[b"a\x1b]133;A\x1b", b"]133;B", b"\x07c"]),
        vec![vt("a\x1b]133;A"), osc133(Osc133Kind::InputStart, ""), vt("c")]
    );
}

/// The cut is neutral: one CAN takes the place of every removed sequence, so that the bytes
/// before and after it cannot join into a sequence that was never in the stream.
#[test]
fn a_can_stands_in_for_every_removed_sequence() {
    fn chunks(input: &[u8]) -> Vec<Chunk<'_>> {
        // The scanner is leaked so that the chunks can outlive this helper.
        let scanner: &'static mut MarkerScanner = Box::leak(Box::default());
        scanner.feed(input).collect()
    }
    let marker = |kind| Chunk::Marker(Marker::Osc133 { kind, params: String::new() });
    let can = Chunk::Vt(&[CAN]);

    assert_eq!(
        chunks(b"ab\x1b]133;A\x07cd"),
        vec![Chunk::Vt(b"ab"), can.clone(), marker(Osc133Kind::PromptStart), Chunk::Vt(b"cd")]
    );
    assert_eq!(
        chunks(b"\x1b]133;A\x07\x1b]133;B\x07"),
        vec![
            can.clone(),
            marker(Osc133Kind::PromptStart),
            can.clone(),
            marker(Osc133Kind::InputStart)
        ]
    );
    // `ESC`, marker, `c` must not reach the VT parser as `ESC c` (full reset).
    assert_eq!(
        chunks(b"\x1b\x1b]133;A\x07c"),
        vec![Chunk::Vt(b"\x1b"), can.clone(), marker(Osc133Kind::PromptStart), Chunk::Vt(b"c")]
    );
    // `ESC [ 3`, marker, `1 m` must not become SGR 31.
    assert_eq!(
        chunks(b"\x1b[3\x1b]133;A\x071m"),
        vec![Chunk::Vt(b"\x1b[3"), can.clone(), marker(Osc133Kind::PromptStart), Chunk::Vt(b"1m")]
    );
    // The two halves of a character must not join over a removed sequence either.
    assert_eq!(
        chunks(b"\xe4\xb8\x1b_G\x1b\\\xad"),
        vec![
            Chunk::Vt(b"\xe4\xb8"),
            can.clone(),
            Chunk::Marker(Marker::Apc { payload: b"G".to_vec() }),
            Chunk::Vt(b"\xad")
        ]
    );
    // A dropped oversized sequence is a removed sequence too.
    let mut scanner = MarkerScanner::new(ScanLimits { max_osc_payload: 4, max_apc_payload: 4 });
    let oversized: Vec<Chunk<'_>> = scanner.feed(b"x\x1b]7;123456\x07y").collect();
    assert_eq!(
        oversized,
        vec![
            Chunk::Vt(b"x"),
            can.clone(),
            Chunk::Marker(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 11 }),
            Chunk::Vt(b"y")
        ]
    );
    // An input CAN right before a marker stays in the stream as well.
    assert_eq!(
        chunks(b"\x18\x1b]133;A\x07"),
        vec![Chunk::Vt(b"\x18"), can.clone(), marker(Osc133Kind::PromptStart)]
    );
    // At the end of the stream the CAN of a dropped sequence is in the tail.
    let mut scanner = MarkerScanner::new(ScanLimits { max_osc_payload: 4, max_apc_payload: 4 });
    assert_eq!(scanner.feed(b"\x1b]7;123456").count(), 0);
    assert_eq!(
        scanner.finish(),
        Tail {
            vt: vec![CAN],
            oversized: Some(Marker::Oversized { source: MarkerSource::Osc(7), dropped: 10 })
        }
    );
}

#[test]
fn dropping_the_iterator_early_keeps_the_scanner_in_step() {
    let mut scanner = MarkerScanner::default();
    {
        let mut feed = scanner.feed(b"abc\x1b]133;A\x07def\x1b]133");
        assert_eq!(feed.next(), Some(Chunk::Vt(b"abc")));
        // Dropped before the marker and the rest were pulled.
    }
    let events = scan_parts(&mut scanner, &[b";B\x07"]);
    assert_eq!(events, vec![osc133(Osc133Kind::InputStart, "")]);
}

#[test]
fn finish_resets_the_scanner() {
    let mut scanner = MarkerScanner::default();
    assert_eq!(scanner.feed(b"\x1b]133;A").count(), 0);
    assert_eq!(scanner.buffered(), 7);
    let tail = scanner.finish();
    assert_eq!(tail, Tail { vt: b"\x1b]133;A".to_vec(), oversized: None });
    assert_eq!(scanner.buffered(), 0);
    assert_eq!(scanner.finish(), Tail::default());
    assert_eq!(scan_parts(&mut scanner, &[b"\x07x"]), vec![vt("\x07x")]);
}

// ---------------------------------------------------------------------------------------------
// Reference model: a whole-buffer scanner with lookahead, written independently of the
// streaming state machine.
// ---------------------------------------------------------------------------------------------

enum Parsed {
    /// A marker (or an oversized report) that consumed this many bytes.
    Marker(Marker, usize),
    /// The ESC does not start a marker.
    NotMarker,
    /// The buffer ends inside a sequence that may still become a marker.
    Unfinished,
    /// The buffer ends inside an oversized sequence; `true` if a trailing ESC is left over.
    UnfinishedDrop(Marker, bool),
}

fn ref_marker(source: MarkerSource, payload: &[u8]) -> Marker {
    let text = || -> String {
        String::from_utf8_lossy(payload).chars().filter(|c| !c.is_control()).collect()
    };
    match source {
        MarkerSource::Apc => Marker::Apc { payload: payload.to_vec() },
        MarkerSource::Osc(7) => Marker::Osc7 { uri: text() },
        MarkerSource::Osc(133) => {
            let text = text();
            let (kind, params) = match text.split_once(';') {
                Some((kind, params)) => (kind, params),
                None => (text.as_str(), ""),
            };
            let kind = match kind {
                "A" => Osc133Kind::PromptStart,
                "B" => Osc133Kind::InputStart,
                "C" => Osc133Kind::OutputStart,
                "D" => Osc133Kind::CommandEnd,
                other => match other.chars().next() {
                    Some(c) if other.len() == 1 && c.is_ascii_alphabetic() => Osc133Kind::Other(c),
                    _ => return Marker::Osc { number: 133, payload: text },
                },
            };
            Marker::Osc133 { kind, params: params.to_owned() }
        }
        MarkerSource::Osc(number) => Marker::Osc { number, payload: text() },
    }
}

/// Parses the sequence that starts with the ESC at `s[0]`.
fn ref_parse(s: &[u8], limits: ScanLimits, extra: &[u32], own: &[(u32, usize)]) -> Parsed {
    let (source, payload_start) = match s.get(1) {
        None => return Parsed::Unfinished,
        Some(b'_') => (MarkerSource::Apc, 2),
        Some(b']') => {
            let mut number: u32 = 0;
            let mut end = 2;
            loop {
                match s.get(end) {
                    None => return Parsed::Unfinished,
                    Some(digit @ b'0'..=b'9') => {
                        if end - 2 == 10 {
                            return Parsed::NotMarker;
                        }
                        let digit = u32::from(digit - b'0');
                        match number.checked_mul(10).and_then(|n| n.checked_add(digit)) {
                            Some(next) => number = next,
                            None => return Parsed::NotMarker,
                        }
                        end += 1;
                    }
                    Some(_) => break,
                }
            }
            let known = number == 133 || number == 7 || number == 7711;
            let listed = extra.contains(&number) || own.iter().any(|(n, _)| *n == number);
            let wanted = end > 2 && (known || listed);
            if !wanted {
                return Parsed::NotMarker;
            }
            match s[end] {
                b';' => (MarkerSource::Osc(number), end + 1),
                // The terminator follows the number directly: empty payload.
                BEL | ESC => (MarkerSource::Osc(number), end),
                _ => return Parsed::NotMarker,
            }
        }
        Some(_) => return Parsed::NotMarker,
    };
    let (limit, is_osc) = match source {
        MarkerSource::Osc(number) => {
            let limit = own.iter().find(|(n, _)| *n == number).map(|(_, limit)| *limit);
            (limit.unwrap_or(limits.max_osc_payload), true)
        }
        MarkerSource::Apc => (limits.max_apc_payload, false),
    };
    let stop = s[payload_start..]
        .iter()
        .position(|&b| b == ESC || b == CAN || b == SUB || (is_osc && b == BEL))
        .map(|offset| payload_start + offset);
    let payload_end = stop.unwrap_or(s.len());
    let payload = &s[payload_start..payload_end];

    if payload.len() > limit {
        let oversized = |dropped| Marker::Oversized { source, dropped };
        return match stop {
            None => Parsed::UnfinishedDrop(oversized(s.len()), false),
            Some(at) if s[at] != ESC => Parsed::Marker(oversized(at + 1), at + 1),
            Some(at) => match s.get(at + 1) {
                None => Parsed::UnfinishedDrop(oversized(at), true),
                Some(b'\\') => Parsed::Marker(oversized(at + 2), at + 2),
                Some(_) => Parsed::Marker(oversized(at), at),
            },
        };
    }
    match stop {
        None => Parsed::Unfinished,
        Some(at) if s[at] == BEL => Parsed::Marker(ref_marker(source, payload), at + 1),
        Some(at) if s[at] == ESC => match s.get(at + 1) {
            None => Parsed::Unfinished,
            Some(b'\\') => Parsed::Marker(ref_marker(source, payload), at + 2),
            Some(_) => Parsed::NotMarker,
        },
        // CAN or SUB.
        Some(_) => Parsed::NotMarker,
    }
}

fn reference(input: &[u8], limits: ScanLimits, extra: &[u32], own: &[(u32, usize)]) -> Vec<Ev> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() {
        if input[i] != ESC {
            push_vt(&mut out, &input[i..=i]);
            i += 1;
            continue;
        }
        match ref_parse(&input[i..], limits, extra, own) {
            Parsed::Marker(marker, used) => {
                out.push(Ev::M(marker));
                i += used;
            }
            Parsed::NotMarker => {
                push_vt(&mut out, &[ESC]);
                i += 1;
            }
            Parsed::Unfinished => {
                push_vt(&mut out, &input[i..]);
                i = input.len();
            }
            Parsed::UnfinishedDrop(marker, trailing_esc) => {
                out.push(Ev::M(marker));
                if trailing_esc {
                    push_vt(&mut out, &[ESC]);
                }
                i = input.len();
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Property tests (spec §5.3 invariants, §14.1 "Property-based")
// ---------------------------------------------------------------------------------------------

const SMALL: ScanLimits = ScanLimits { max_osc_payload: 12, max_apc_payload: 20 };
const EXTRA: &[u32] = &[9, 633];
/// OSC numbers with a limit of their own: a longer one, and a shorter one.
const OWN: &[(u32, usize)] = &[(52, 30), (9, 4)];

/// Byte streams dense in introducers, terminators, and aborts, so that every state of the
/// scanner is reached often. The limits are small so that oversized payloads are common too.
fn stream() -> impl Strategy<Value = Vec<u8>> {
    let fragment = prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 0..6),
        4 => "[ -~]{0,8}".prop_map(String::into_bytes),
        2 => "[ -~]{10,30}".prop_map(String::into_bytes),
        6 => Just(vec![ESC]),
        3 => Just(b"]".to_vec()),
        2 => Just(b"_".to_vec()),
        3 => Just(b"\\".to_vec()),
        3 => Just(vec![BEL]),
        1 => Just(vec![CAN]),
        1 => Just(vec![SUB]),
        3 => Just(b";".to_vec()),
        2 => Just(b"133".to_vec()),
        2 => Just(b"7".to_vec()),
        1 => Just(b"9".to_vec()),
        1 => Just(b"7711".to_vec()),
        1 => Just(b"633".to_vec()),
        1 => Just(b"52".to_vec()),
        1 => Just(b"\x1b]52;".to_vec()),
        1 => Just(b"0".to_vec()),
        2 => Just(b"\x1b]133;".to_vec()),
        1 => Just(b"\x1b]7;".to_vec()),
        1 => Just(b"\x1b_G".to_vec()),
        2 => Just(b"\x1b\\".to_vec()),
        1 => Just(b"A".to_vec()),
        1 => Just(b"D;0".to_vec()),
        1 => Just("é日\u{9b}".as_bytes().to_vec()),
    ];
    proptest::collection::vec(fragment, 0..40).prop_map(|parts| parts.concat())
}

/// Splits `data` at the given cut points (taken modulo the length).
fn split_at_cuts<'a>(data: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
    let mut points: Vec<usize> = cuts.iter().map(|cut| cut % (data.len() + 1)).collect();
    points.sort_unstable();
    let mut parts = Vec::new();
    let mut start = 0;
    for point in points {
        parts.push(&data[start..point]);
        start = point;
    }
    parts.push(&data[start..]);
    parts
}

fn small_scanner() -> MarkerScanner {
    OWN.iter().fold(MarkerScanner::new(SMALL).with_extra_osc(EXTRA), |scanner, (number, limit)| {
        scanner.with_osc_limit(*number, *limit)
    })
}

/// One piece of a stream whose scan result is known by construction.
#[derive(Debug, Clone)]
enum Piece {
    Text(Vec<u8>),
    Marker(Vec<u8>, Marker),
}

fn piece() -> impl Strategy<Value = Piece> {
    let text = proptest::collection::vec(any::<u8>().prop_filter("no ESC", |b| *b != ESC), 1..40)
        .prop_map(Piece::Text);
    let terminator = prop_oneof![Just("\x07"), Just("\x1b\\")];
    let prompt = (0usize..4, proptest::option::of(0i32..256), terminator.clone()).prop_map(
        |(kind, code, terminator)| {
            let (letter, kind) = [
                ('A', Osc133Kind::PromptStart),
                ('B', Osc133Kind::InputStart),
                ('C', Osc133Kind::OutputStart),
                ('D', Osc133Kind::CommandEnd),
            ][kind];
            let (suffix, params) = match code {
                Some(code) => (format!(";{code}"), code.to_string()),
                None => (String::new(), String::new()),
            };
            Piece::Marker(
                format!("\x1b]133;{letter}{suffix}{terminator}").into_bytes(),
                Marker::Osc133 { kind, params },
            )
        },
    );
    let cwd = ("[a-z/%0-9]{0,30}", terminator).prop_map(|(path, terminator)| {
        Piece::Marker(
            format!("\x1b]7;file://h/{path}{terminator}").into_bytes(),
            Marker::Osc7 { uri: format!("file://h/{path}") },
        )
    });
    let apc = "[A-Za-z0-9=,;]{0,30}".prop_map(|payload| {
        Piece::Marker(
            format!("\x1b_{payload}\x1b\\").into_bytes(),
            Marker::Apc { payload: payload.into_bytes() },
        )
    });
    prop_oneof![3 => text, 2 => prompt, 1 => cwd, 1 => apc]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    /// Any split of any byte stream yields the same VT bytes and the same markers, at the same
    /// positions, as feeding the stream in one piece.
    #[test]
    fn any_split_gives_the_same_result(
        data in stream(),
        cuts in proptest::collection::vec(any::<usize>(), 0..8),
    ) {
        let whole = scan_parts(&mut small_scanner(), &[&data]);
        let parts = split_at_cuts(&data, &cuts);
        let split = scan_parts(&mut small_scanner(), &parts);
        prop_assert_eq!(&split, &whole);

        let bytes: Vec<&[u8]> = data.chunks(1).collect();
        let bytewise = scan_parts(&mut small_scanner(), &bytes);
        prop_assert_eq!(&bytewise, &whole);
    }

    /// The streaming scanner agrees with the whole-buffer reference model.
    #[test]
    fn streaming_scanner_matches_the_reference_model(
        data in stream(),
        cuts in proptest::collection::vec(any::<usize>(), 0..8),
    ) {
        let expected = reference(&data, SMALL, EXTRA, OWN);
        let parts = split_at_cuts(&data, &cuts);
        let actual = scan_parts(&mut small_scanner(), &parts);
        prop_assert_eq!(actual, expected);
    }

    /// Every byte is accounted for: it is VT data, part of a marker, or counted as dropped.
    /// Arbitrary bytes without ESC are never changed at all.
    #[test]
    fn bytes_without_esc_are_identity(
        data in proptest::collection::vec(any::<u8>().prop_filter("no ESC", |b| *b != ESC), 0..300),
        cuts in proptest::collection::vec(any::<usize>(), 0..8),
    ) {
        let parts = split_at_cuts(&data, &cuts);
        let events = scan_parts(&mut MarkerScanner::default(), &parts);
        let expected = if data.is_empty() { vec![] } else { vec![Ev::Vt(data.clone())] };
        prop_assert_eq!(events, expected);
    }

    /// For a stream built from text and well-formed markers, the VT bytes are exactly the text
    /// in order and the markers are exactly the markers in order: nothing lost, nothing
    /// reordered, each marker at its byte position.
    #[test]
    fn no_byte_is_lost_or_reordered(
        pieces in proptest::collection::vec(piece(), 0..30),
        cuts in proptest::collection::vec(any::<usize>(), 0..8),
    ) {
        let mut data = Vec::new();
        let mut expected = Vec::new();
        for piece in &pieces {
            match piece {
                Piece::Text(text) => {
                    data.extend_from_slice(text);
                    push_vt(&mut expected, text);
                },
                Piece::Marker(raw, marker) => {
                    data.extend_from_slice(raw);
                    expected.push(Ev::M(marker.clone()));
                },
            }
        }
        let parts = split_at_cuts(&data, &cuts);
        let events = scan_parts(&mut MarkerScanner::default(), &parts);
        prop_assert_eq!(events, expected);
    }

    /// Accounting over arbitrary streams: VT bytes plus dropped bytes never exceed the input,
    /// and the VT bytes are a subsequence of the input.
    #[test]
    fn vt_bytes_are_a_subsequence_of_the_input(data in stream()) {
        let events = scan_parts(&mut small_scanner(), &[&data]);
        let mut vt_bytes = Vec::new();
        let mut dropped = 0;
        for event in &events {
            match event {
                Ev::Vt(bytes) => vt_bytes.extend_from_slice(bytes),
                Ev::M(Marker::Oversized { dropped: count, .. }) => dropped += count,
                Ev::M(_) => {},
            }
        }
        prop_assert!(vt_bytes.len() + dropped <= data.len());
        let mut rest = data.iter();
        for byte in &vt_bytes {
            prop_assert!(rest.any(|candidate| candidate == byte), "VT bytes out of order");
        }
    }
}
