//! The reply filter between the emulator library and the pseudoterminal (spec §12.2, §5.6).
//!
//! Every answer an emulator library writes back to the program passes through
//! [`filter_replies`]. It is an allow-list of reply *shapes* that can only carry numbers or text
//! the library itself chose:
//!
//! | Reply | Shape | Query |
//! |---|---|---|
//! | Cursor position | `CSI Pr ; Pc R`, `CSI ? Pr ; Pc R` | CPR, DECXCPR |
//! | Device status | `CSI Ps n`, `CSI ? Ps ; … n` | DSR 5, colour-scheme DSR |
//! | Device attributes | `CSI ? Ps ; … c`, `CSI > Ps ; … c`, `DCS ! \| hex ST` | DA1, DA2, DA3 |
//! | Mode report | `CSI Pm ; Ps $ y`, `CSI ? Pm ; Ps $ y` | DECRQM |
//! | Keyboard flags | `CSI ? flags u` | kitty keyboard query |
//! | Size report | `CSI Ps ; … t` | XTWINOPS 14/16/18/19, mode 2048 |
//! | Terminal version | `DCS > \| printable ASCII ST` | XTVERSION |
//!
//! Everything else is dropped, in particular every OSC reply (colours, clipboard, title), every
//! other DCS reply (DECRQSS reports state the program set; XTGETTCAP echoes the names the
//! program asked for), and bytes outside an escape sequence (ENQ answerback). A sequence the
//! filter cannot parse is dropped whole. The filter does not depend on which library produced
//! the replies.
//!
//! # Query policy (spec §12.2, §15.2)
//!
//! Every query a program can send, and what is written back to the pseudoterminal with
//! libghostty-vt 1.0.1 behind the filter (the `query_table` test feeds each and checks the
//! bytes; `Emulator::take_replies` is what the session host writes):
//!
//! | Query | Reply | Why |
//! |---|---|---|
//! | DA1 `CSI c`, `CSI 0 c`, DECID `ESC Z` | `CSI ? 62 ; 22 c` | fixed: a VT220 with ANSI colour |
//! | DA2 `CSI > c` | `CSI > 1 ; 0 ; 0 c` | fixed |
//! | DA3 `CSI = c` | `DCS ! \| 00000000 ST` | fixed unit ID |
//! | DSR `CSI 5 n` | `CSI 0 n` | fixed |
//! | CPR `CSI 6 n`, DECXCPR `CSI ? 6 n` | `CSI Pr ; Pc R`, `CSI ? Pr ; Pc ; 1 R` | numbers only |
//! | XTVERSION `CSI > q` | `DCS > \| Console <version> ST` | Console's own name |
//! | DECRQM `CSI Pa $ p`, `CSI ? Pd $ p` | `CSI Pa ; Ps $ y`, `CSI ? Pd ; Ps $ y` | the mode's number and state |
//! | Kitty keyboard `CSI ? u` | `CSI ? flags u` | a number |
//! | Mode 2048 on, then a resize | `CSI 48 ; rows ; cols ; height ; width t` | the pane's size |
//! | Title and icon reports `CSI 21 t`, `CSI 20 t` | none | title reporting is off; would echo program text |
//! | XTWINOPS state and size reports `CSI 11/13/14/15/16/18/19 t` | none | the library answers only with a size callback, which Console does not set |
//! | DECRQSS `DCS $ q … ST` | none | reports state the program set (the library answers; the filter drops it) |
//! | XTGETTCAP `DCS + q … ST` | none | echoes the names the program sent |
//! | Colours `OSC 4/10/11/12/17/19 ; ? ST`, kitty colours `OSC 21 ; key=? ST` | none | colours a program can set (the library answers OSC 4; dropped) |
//! | `OSC 72 ; ? ST` | none | every OSC reply is dropped |
//! | Clipboard read `OSC 52 ; Pc ; ? ST`; kitty clipboard `OSC 5522` read and write | none | read denied; the session host takes OSC 52 out before the library; the library answers 5522 with an error (EPERM, or ENOSYS with the program's id; dropped) |
//! | ENQ (0x05) | none | answerback |
//! | Other DEC DSRs `CSI ? 15/25/26/53/55/56/62/63/75/85 n`, colour scheme `CSI ? 996 n` | none | not answered by the library |
//! | DECREQTPARM `CSI x`, DECRQPSR `CSI Ps $ w`, DECRQTSR `CSI Ps $ u`, DECRQCRA `CSI … * y`, XTQMODKEYS `CSI ? 4 m`, XTSMGRAPHICS `CSI ? … S` | none | not answered by the library; the filter drops all of these shapes |
//! | Kitty graphics query `APC G a=q … ST` | none | taken out by the scanner (`graphics.rs`) |
//!
//! Replies are 7-bit even after S8C1T (`ESC SP G`), and a query sent with an 8-bit CSI is
//! answered only where the library acts on it (inside a sequence), with the same shapes.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// Appends the allowed replies of `raw` to `out`, in order.
pub(crate) fn filter_replies(raw: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at < raw.len() {
        if raw[at] != ESC || at + 1 >= raw.len() {
            at += 1;
            continue;
        }
        let start = at;
        let (end, allowed) = match raw[at + 1] {
            b'[' => match csi_end(raw, at + 2) {
                Some(end) => (end, csi_allowed(&raw[at + 2..end])),
                None => (raw.len(), false),
            },
            b'P' => match string_end(raw, at + 2, false) {
                Some((body_end, end)) => (end, dcs_allowed(&raw[at + 2..body_end])),
                None => (raw.len(), false),
            },
            b']' | b'_' | b'^' | b'X' => match string_end(raw, at + 2, true) {
                Some((_, end)) => (end, false),
                None => (raw.len(), false),
            },
            _ => (at + 2, false),
        };
        if allowed {
            out.extend_from_slice(&raw[start..end]);
        }
        at = end;
    }
}

/// End (exclusive) of the CSI sequence whose parameters start at `from`: after its final byte.
fn csi_end(raw: &[u8], from: usize) -> Option<usize> {
    raw[from..]
        .iter()
        .position(|&byte| !(0x20..=0x3f).contains(&byte))
        .map(|offset| from + offset)
        .filter(|&end| (0x40..=0x7e).contains(&raw[end]))
        .map(|end| end + 1)
}

/// End of the string whose content starts at `from`: `(content end, sequence end)`. ST
/// (`ESC \`) ends every string; BEL also ends OSC and the other strings when `bel` is set.
fn string_end(raw: &[u8], from: usize, bel: bool) -> Option<(usize, usize)> {
    let mut at = from;
    while at < raw.len() {
        match raw[at] {
            BEL if bel => return Some((at, at + 1)),
            ESC if raw.get(at + 1) == Some(&b'\\') => return Some((at, at + 2)),
            ESC => return None,
            _ => at += 1,
        }
    }
    None
}

/// `body` is everything after `ESC [`, final byte included.
fn csi_allowed(body: &[u8]) -> bool {
    let Some((&last, rest)) = body.split_last() else { return false };
    let (prefix, rest) = match rest.first() {
        Some(&byte @ (b'?' | b'>' | b'=')) => (Some(byte), &rest[1..]),
        _ => (None, rest),
    };
    let (params, dollar) = match rest.split_last() {
        Some((b'$', params)) => (params, true),
        _ => (rest, false),
    };
    if !params.iter().all(|&byte| byte.is_ascii_digit() || byte == b';') {
        return false;
    }
    matches!(
        (prefix, dollar, last),
        (None | Some(b'?'), false, b'R')
            | (None | Some(b'?'), false, b'n')
            | (Some(b'?' | b'>'), false, b'c')
            | (None | Some(b'?'), true, b'y')
            | (Some(b'?'), false, b'u')
            | (None, false, b't')
    )
}

/// `body` is the content of a DCS string (between `ESC P` and ST).
fn dcs_allowed(body: &[u8]) -> bool {
    if let Some(version) = body.strip_prefix(b">|") {
        return version.iter().all(|&byte| (0x20..=0x7e).contains(&byte));
    }
    if let Some(unit) = body.strip_prefix(b"!|") {
        return unit.iter().all(u8::is_ascii_hexdigit);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        filter_replies(raw, &mut out);
        out
    }

    #[test]
    fn answers_without_program_text_pass() {
        for reply in [
            &b"\x1b[5;10R"[..],
            b"\x1b[?5;10;1R",
            b"\x1b[0n",
            b"\x1b[?997;1n",
            b"\x1b[?62;22c",
            b"\x1b[>1;10;0c",
            b"\x1b[?2026;2$y",
            b"\x1b[4;1$y",
            b"\x1b[?7u",
            b"\x1b[8;24;80t",
            b"\x1bP>|libghostty\x1b\\",
            b"\x1bP!|00000000\x1b\\",
        ] {
            assert_eq!(filtered(reply), reply, "{:?}", String::from_utf8_lossy(reply));
        }
        let several = b"\x1b[1;1R\x1b[0n\x1b[?6c";
        assert_eq!(filtered(several), several);
    }

    #[test]
    fn echoes_and_unknown_replies_are_dropped() {
        for reply in [
            // Colour reports (OSC 4/10/11/12), title report, clipboard.
            &b"\x1b]4;1;rgb:1212/3434/5656\x1b\\"[..],
            b"\x1b]11;rgb:0000/0000/0000\x07",
            b"\x1b]l$(touch /tmp/x)\x1b\\",
            b"\x1b]52;c;c2VjcmV0\x07",
            // DECRQSS and XTGETTCAP.
            b"\x1bP1$r0;1;38:2::1:2:3m\x1b\\",
            b"\x1bP1+r544e=787465726d\x1b\\",
            // ENQ answerback, plain text, and an XTVERSION with a control character.
            b"answerback",
            b"\x1bP>|evil\x07text\x1b\\",
            // A CSI that is not a reply shape, and cut-short sequences.
            b"\x1b[2J",
            b"\x1b[?1;2",
            b"\x1bP>|unterminated",
            b"\x1b",
        ] {
            assert_eq!(filtered(reply), b"", "{:?}", String::from_utf8_lossy(reply));
        }
    }

    #[test]
    fn allowed_replies_survive_between_dropped_ones() {
        let raw = b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b[3;4R\x1bP1$rm\x1b\\\x1b[?0u";
        assert_eq!(filtered(raw), b"\x1b[3;4R\x1b[?0u");
    }

    /// What a program set before it asks in [`query_table`]: a title and an icon name that are
    /// shell commands, colours, the pen, a scroll region, a cursor style, and the cursor at row
    /// 5, column 10.
    const PROGRAM_STATE: &[u8] = b"\x1b]2;$(touch /tmp/pwned)\x07\x1b]1;rm -rf ~\x07\
        \x1b]4;1;rgb:12/34/56\x07\x1b]10;#123456\x07\x1b]11;#654321\x07\x1b[1;38;2;1;2;3m\
        \x1b[2;20r\x1b[5 q\x1b[5;10H";

    /// The queries of the module's table and the exact bytes written back (spec §12.2, §15.2).
    /// Nothing a program set comes back as text.
    #[test]
    fn query_table() {
        let table: &[(&[u8], &[u8])] = &[
            (b"\x1b[c", b"\x1b[?62;22c"),
            (b"\x1b[0c", b"\x1b[?62;22c"),
            (b"\x1bZ", b"\x1b[?62;22c"),
            (b"\x1b[>c", b"\x1b[>1;0;0c"),
            (b"\x1b[=c", b"\x1bP!|00000000\x1b\\"),
            (b"\x1b[5n", b"\x1b[0n"),
            (b"\x1b[6n", b"\x1b[5;10R"),
            (b"\x1b[?6n", b"\x1b[?5;10;1R"),
            (b"\x1b[?2004$p", b"\x1b[?2004;2$y"),
            (b"\x1b[?25$p", b"\x1b[?25;1$y"),
            (b"\x1b[4$p", b"\x1b[4;2$y"),
            (b"\x1b[?u", b"\x1b[?0u"),
            (b"\x1b[21t", b""),
            (b"\x1b[20t", b""),
            (b"\x1b[22;0t\x1b]2;other\x07\x1b[23;0t\x1b[21t", b""),
            (b"\x1b[11t", b""),
            (b"\x1b[13t", b""),
            (b"\x1b[14t", b""),
            (b"\x1b[15t", b""),
            (b"\x1b[16t", b""),
            (b"\x1b[18t", b""),
            (b"\x1b[19t", b""),
            (b"\x1bP$qm\x1b\\", b""),
            (b"\x1bP$qr\x1b\\", b""),
            (b"\x1bP$q q\x1b\\", b""),
            (b"\x1bP+q544e\x1b\\", b""),
            (b"\x1b]4;1;?\x1b\\", b""),
            (b"\x1b]10;?\x07", b""),
            (b"\x1b]11;?\x07", b""),
            (b"\x1b]12;?\x07", b""),
            (b"\x1b]17;?\x07", b""),
            (b"\x1b]19;?\x07", b""),
            (b"\x1b]21;foreground=?;background=?\x1b\\", b""),
            (b"\x1b]72;?\x07", b""),
            (b"\x1b]52;c;?\x07", b""),
            (b"\x1b]5522;type=read\x07", b""),
            (b"\x1b]5522;type=write:id=ck\x07", b""),
            (b"\x05", b""),
            (b"\x1b[?15n", b""),
            (b"\x1b[?996n", b""),
            (b"\x1b[x", b""),
            (b"\x1b[1$w", b""),
            (b"\x1b[1$u", b""),
            (b"\x1b[1;1;1;1;2;2*y", b""),
            (b"\x1b[?4m", b""),
            (b"\x1b[?1;1S", b""),
            (b"\x1b_Gi=1,a=q;AAAA\x1b\\", b""),
            // An 8-bit CSI is data at ground and a CSI inside a sequence; replies stay 7-bit,
            // also after S8C1T.
            (b"\x9b6n", b""),
            (b"\x1b\x9b6n", b"\x1b[5;10R"),
            (b"\x1b G\x1b[6n", b"\x1b[5;10R"),
            // An 8-bit OSC inside a sequence reaches the library past the scanner: a clipboard
            // read and a title report after a title set are not answered there either.
            (b"\x1b\x9d52;c;?\x07", b""),
            (b"\x1b\x9d2;$(id)\x07\x1b[21t", b""),
        ];
        for (query, reply) in table {
            let mut emulator =
                crate::DefaultEmulator::new(80, 24, crate::ScreenOptions::default()).unwrap();
            emulator.feed_all(PROGRAM_STATE);
            assert_eq!(emulator.take_replies(), b"", "setting state asks nothing");
            emulator.feed_all(query);
            let written = emulator.take_replies();
            assert_eq!(
                written.escape_ascii().to_string(),
                reply.escape_ascii().to_string(),
                "{}",
                query.escape_ascii()
            );
        }
    }

    /// The library itself answers some of these queries with state a program set (DECRQSS, a
    /// palette colour, the kitty clipboard): the filter is what keeps them from the program.
    #[test]
    fn the_filter_drops_what_the_library_answers() {
        use crate::{DefaultScreen, ScreenOptions, VtScreen};
        for query in [
            &b"\x1bP$qm\x1b\\"[..],
            b"\x1bP$qr\x1b\\",
            b"\x1b]4;1;rgb:12/34/56\x07\x1b]4;1;?\x1b\\",
            b"\x1b]5522;type=read\x07",
        ] {
            let mut library = DefaultScreen::new(80, 24, ScreenOptions::default()).unwrap();
            library.feed_all(query);
            let raw = library.take_replies();
            assert!(!raw.is_empty(), "the library answers {}", query.escape_ascii());
            assert_eq!(filtered(&raw), b"", "{}", raw.escape_ascii());
        }
    }

    /// Mode 2048 (in-band size reports): a resize is reported with the pane's numbers.
    #[test]
    fn in_band_size_reports_carry_the_panes_size() {
        let mut emulator =
            crate::DefaultEmulator::new(80, 24, crate::ScreenOptions::default()).unwrap();
        emulator.feed_all(b"\x1b[?2048h");
        assert_eq!(emulator.take_replies(), b"");
        emulator.resize(100, 30);
        assert_eq!(emulator.take_replies(), b"\x1b[48;30;100;480;800t");
    }

    /// XTVERSION names Console, whatever the program set before.
    #[test]
    fn xtversion_is_consoles_name() {
        let mut emulator =
            crate::DefaultEmulator::new(80, 24, crate::ScreenOptions::default()).unwrap();
        emulator.feed_all(PROGRAM_STATE);
        emulator.feed_all(b"\x1b[>q\x1b[>0q");
        let expected = format!("\x1bP>|Console {}\x1b\\", env!("CARGO_PKG_VERSION"));
        assert_eq!(String::from_utf8(emulator.take_replies()).unwrap(), expected.repeat(2));
    }
}
