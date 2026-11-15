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
}
