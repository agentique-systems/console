//! DECBKM, the backarrow key mode (xterm ctlseqs "DECBKM", DECSET 67): Backspace sends BS when
//! it is set and DEL when it is not; Control swaps the two.

use console_terminal::Modes;

use super::*;

fn bytes(modes: &Modes, mods: Modifiers) -> Vec<u8> {
    key(&press(BACKSPACE, mods), modes).expect("Backspace produces bytes")
}

#[test]
fn backspace_is_del_by_default_and_bs_with_the_mode_set() {
    let reset = Modes::default();
    let set = Modes { backarrow_sends_bs: true, ..Modes::default() };
    assert_eq!(bytes(&reset, NONE), b"\x7f");
    assert_eq!(bytes(&set, NONE), b"\x08");
}

#[test]
fn control_swaps_the_two_bytes() {
    let reset = Modes::default();
    let set = Modes { backarrow_sends_bs: true, ..Modes::default() };
    assert_eq!(bytes(&reset, C), b"\x08");
    assert_eq!(bytes(&set, C), b"\x7f");
}

#[test]
fn alt_prefixes_escape_to_the_chosen_byte() {
    let set = Modes { backarrow_sends_bs: true, ..Modes::default() };
    assert_eq!(bytes(&set, A), b"\x1b\x08");
}

#[test]
fn the_kitty_protocol_gives_the_same_bytes_as_legacy_for_an_unmodified_backspace() {
    let set = Modes { backarrow_sends_bs: true, kitty_keyboard: 0b1, ..Modes::default() };
    assert_eq!(bytes(&set, NONE), b"\x08");
    // With a modifier the protocol reports the key itself, whatever the mode.
    assert_eq!(bytes(&set, C), b"\x1b[127;5u");
}
