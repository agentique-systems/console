//! The live cell's key rules (spec §3.5, §5.5; Spike I), without GPUI.
//!
//! A key that types a character reaches a GPUI window twice: as a key-down with the character
//! in `key_char`, and, if no listener stopped the key-down, as text through the input handler,
//! with dead keys and AltGr applied (`TranslateMessage`, `WM_CHAR`). The rules:
//!
//! 1. **One source of text.** A key-down with a character and without Control, Alt, or Super
//!    is left to the text path ([`Route::Text`]): its key event is held back until the text it
//!    produced arrives, and is sent with that text. Every other key-down is sent at once with
//!    its own character, if any, and stopped ([`Route::Key`]), so no text follows it.
//! 2. **A dead key** is a key left to the text path whose text never arrives. Nothing is sent
//!    for it, neither press nor release: the character it composes comes with the next key
//!    (`^` then `e`: one key event `e` with text `ê`), as the session host's encoder expects.
//! 3. **Text without a key** (an input method's commit, the emoji panel) is one
//!    [`InputEvent::Text`].
//! 4. **No release without a press.** A release is sent only for a key whose press was sent;
//!    the input method consumes the presses of the keys it composes with, and their releases
//!    are dropped. When the live cell loses the focus, every key still down is released.

use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, MAX_KEY_TEXT_BYTES, Modifiers};

/// Identifies a physical key between its press and its release.
pub(crate) type PressId = u64;

/// Most keys tracked as held at once; further presses are sent but their releases are not.
const MAX_HELD: usize = 32;

/// A key-down, as the platform layer describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyDown {
    pub(crate) key: Key,
    pub(crate) id: PressId,
    pub(crate) repeat: bool,
    pub(crate) modifiers: Modifiers,
    /// The character GPUI says the key produces (`Keystroke::key_char`).
    pub(crate) key_char: Option<String>,
    /// USB HID usage of the physical key.
    pub(crate) physical: Option<u16>,
    /// For a character key, the character it produces with Shift on the current layout
    /// (C-2.2), where the platform gives it.
    pub(crate) shifted: Option<char>,
    /// The Windows virtual-key code (C-2.2), where the platform gives it.
    pub(crate) windows_vk: Option<u16>,
}

/// A key whose press was sent: what its release carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    id: PressId,
    key: Key,
    physical: Option<u16>,
    shifted: Option<char>,
    windows_vk: Option<u16>,
}

impl Held {
    /// The key's release with `modifiers`.
    fn release(self, modifiers: Modifiers) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: self.key,
            action: KeyAction::Release,
            modifiers,
            text: String::new(),
            physical: self.physical,
            shifted: self.shifted,
            windows_vk: self.windows_vk,
        })
    }
}

/// Where a key-down goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// Leave the key-down to GPUI: its text comes through the input handler.
    Text,
    /// The key was sent; stop the key-down so that no text follows.
    Key,
}

/// The key state of one live cell.
#[derive(Debug, Default)]
pub(crate) struct KeyCapture {
    /// A key left to the text path, waiting for its text.
    pending: Option<(PressId, KeyEvent)>,
    /// Keys whose press was sent.
    held: Vec<Held>,
}

impl KeyCapture {
    /// A key went down. Events to send are appended to `out`.
    pub(crate) fn key_down(&mut self, down: KeyDown, out: &mut Vec<InputEvent>) -> Route {
        self.flush();
        let modifiers = down.modifiers;
        let command = modifiers.ctrl()
            || modifiers.alt()
            || modifiers.contains(Modifiers::SUPER_LEFT)
            || modifiers.contains(Modifiers::SUPER_RIGHT);
        let text = down.key_char.as_deref().map(printable).unwrap_or_default();
        let mut event = KeyEvent {
            key: down.key,
            action: if down.repeat { KeyAction::Repeat } else { KeyAction::Press },
            modifiers,
            text: String::new(),
            physical: down.physical,
            shifted: down.shifted,
            windows_vk: down.windows_vk,
        };
        if !text.is_empty() && !command {
            self.pending = Some((down.id, event));
            Route::Text
        } else {
            event.text = cut(&text, MAX_KEY_TEXT_BYTES).to_owned();
            self.send_press(down.id, event, out);
            Route::Key
        }
    }

    /// A key went up. True when its release was sent (the key-up should be stopped).
    pub(crate) fn key_up(
        &mut self,
        id: PressId,
        modifiers: Modifiers,
        out: &mut Vec<InputEvent>,
    ) -> bool {
        if self.pending.as_ref().is_some_and(|(pending, _)| *pending == id) {
            self.flush();
        }
        let Some(index) = self.held.iter().position(|held| held.id == id) else {
            // A release whose press was never sent: a dead key, or an input method consumed
            // the press.
            return false;
        };
        out.push(self.held.remove(index).release(modifiers));
        true
    }

    /// Text arrived through the input handler: the waiting key's text, or text of its own.
    pub(crate) fn text(&mut self, text: &str, out: &mut Vec<InputEvent>) {
        let text = printable(text);
        if text.is_empty() {
            return;
        }
        match self.pending.take() {
            Some((id, mut event)) if text.len() <= MAX_KEY_TEXT_BYTES => {
                event.text = text;
                self.send_press(id, event, out);
            }
            Some((id, event)) => {
                // More text than a key produces: the key goes alone, the text as text.
                self.send_press(id, event, out);
                out.push(InputEvent::Text(text));
            }
            None => out.push(InputEvent::Text(text)),
        }
    }

    /// Ends the wait of a key whose text never came (a dead key): nothing is sent for it.
    pub(crate) fn flush(&mut self) {
        self.pending = None;
    }

    /// The live cell lost the focus: every key still down is released, so that no program
    /// sees a key held forever.
    pub(crate) fn focus_lost(&mut self, out: &mut Vec<InputEvent>) {
        self.flush();
        out.extend(self.held.drain(..).map(|held| held.release(Modifiers::empty())));
    }

    /// Sends a press (or repeat) and remembers the key as held, for its release.
    fn send_press(&mut self, id: PressId, event: KeyEvent, out: &mut Vec<InputEvent>) {
        if !self.held.iter().any(|held| held.id == id) && self.held.len() < MAX_HELD {
            self.held.push(Held {
                id,
                key: event.key,
                physical: event.physical,
                shifted: event.shifted,
                windows_vk: event.windows_vk,
            });
        }
        out.push(InputEvent::Key(event));
    }
}

/// `text` without control characters (key and committed text never carry them, C-2.0).
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// The longest prefix of `text` of at most `max` bytes that ends on a character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use console_domain::input::NamedKey;

    use super::*;

    fn down(key: Key, id: PressId, modifiers: Modifiers, key_char: Option<&str>) -> KeyDown {
        KeyDown {
            key,
            id,
            repeat: false,
            modifiers,
            key_char: key_char.map(str::to_owned),
            physical: Some(id as u16),
            shifted: None,
            windows_vk: None,
        }
    }

    /// C-2.2: a key's shifted character and Windows virtual key go with its press and its
    /// release, on the key path and the text path.
    #[test]
    fn the_shifted_character_and_the_virtual_key_go_with_press_and_release() {
        let fields = |event: &InputEvent| match event {
            InputEvent::Key(key) => (key.action, key.shifted, key.windows_vk),
            other => panic!("not a key: {other:?}"),
        };
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        let two = KeyDown {
            shifted: Some('@'),
            windows_vk: Some(0x32),
            ..down(Key::Char('2'), 3, Modifiers::CTRL_LEFT | Modifiers::SHIFT_LEFT, None)
        };
        assert_eq!(capture.key_down(two, &mut out), Route::Key);
        assert!(capture.key_up(3, Modifiers::empty(), &mut out));
        let o = KeyDown {
            shifted: Some('Ö'),
            windows_vk: Some(0xC0),
            ..down(Key::Char('ö'), 0x33, Modifiers::empty(), Some("ö"))
        };
        assert_eq!(capture.key_down(o, &mut out), Route::Text);
        capture.text("ö", &mut out);
        capture.focus_lost(&mut out);
        let seen: Vec<_> = out.iter().map(fields).collect();
        assert_eq!(
            seen,
            [
                (KeyAction::Press, Some('@'), Some(0x32)),
                (KeyAction::Release, Some('@'), Some(0x32)),
                (KeyAction::Press, Some('Ö'), Some(0xC0)),
                (KeyAction::Release, Some('Ö'), Some(0xC0)),
            ]
        );
    }

    fn key(event: &InputEvent) -> (&Key, KeyAction, &str) {
        match event {
            InputEvent::Key(key) => (&key.key, key.action, key.text.as_str()),
            other => panic!("not a key: {other:?}"),
        }
    }

    #[test]
    fn a_typed_character_is_sent_once_with_the_text_that_arrived() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        let route =
            capture.key_down(down(Key::Char('a'), 4, Modifiers::empty(), Some("a")), &mut out);
        assert_eq!(route, Route::Text);
        assert!(out.is_empty());
        capture.text("a", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(key(&out[0]), (&Key::Char('a'), KeyAction::Press, "a"));
        assert!(capture.key_up(4, Modifiers::empty(), &mut out));
        assert_eq!(key(&out[1]), (&Key::Char('a'), KeyAction::Release, ""));
    }

    #[test]
    fn a_dead_key_sends_nothing_and_the_next_key_carries_the_composed_character() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        capture.key_down(down(Key::Char('^'), 0x29, Modifiers::empty(), Some("^")), &mut out);
        assert!(!capture.key_up(0x29, Modifiers::empty(), &mut out));
        capture.key_down(down(Key::Char('e'), 0x12, Modifiers::empty(), Some("e")), &mut out);
        capture.text("ê", &mut out);
        assert!(capture.key_up(0x12, Modifiers::empty(), &mut out));
        let keys: Vec<_> = out.iter().map(key).collect();
        assert_eq!(
            keys,
            vec![
                (&Key::Char('e'), KeyAction::Press, "ê"),
                (&Key::Char('e'), KeyAction::Release, "")
            ]
        );
        // A dead key followed by a key it does not combine with: both characters arrive.
        out.clear();
        capture.key_down(down(Key::Char('^'), 0x29, Modifiers::empty(), Some("^")), &mut out);
        capture.key_down(down(Key::Char('x'), 0x2D, Modifiers::empty(), Some("x")), &mut out);
        capture.text("^", &mut out);
        capture.text("x", &mut out);
        assert_eq!(key(&out[0]), (&Key::Char('x'), KeyAction::Press, "^"));
        assert_eq!(out[1], InputEvent::Text("x".into()));
    }

    #[test]
    fn control_chords_and_keys_without_text_go_on_the_key_path() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        let ctrl_c =
            capture.key_down(down(Key::Char('c'), 0x2E, Modifiers::CTRL_LEFT, None), &mut out);
        let enter = capture
            .key_down(down(Key::Named(NamedKey::Enter), 0x1C, Modifiers::empty(), None), &mut out);
        // A real Control+Alt chord types on some layouts but stays a chord.
        let chord = capture.key_down(
            down(Key::Char('q'), 0x10, Modifiers::CTRL_LEFT | Modifiers::ALT_LEFT, Some("@")),
            &mut out,
        );
        assert_eq!((ctrl_c, enter, chord), (Route::Key, Route::Key, Route::Key));
        assert_eq!(key(&out[2]), (&Key::Char('q'), KeyAction::Press, "@"));
    }

    #[test]
    fn altgr_types_through_the_text_path() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        let route =
            capture.key_down(down(Key::Char('q'), 0x10, Modifiers::ALT_GRAPH, Some("@")), &mut out);
        assert_eq!(route, Route::Text);
        capture.text("@", &mut out);
        assert_eq!(key(&out[0]), (&Key::Char('q'), KeyAction::Press, "@"));
    }

    #[test]
    fn a_commit_without_a_key_is_one_text_and_orphan_releases_are_dropped() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        capture.text("日本", &mut out);
        assert_eq!(out, vec![InputEvent::Text("日本".into())]);
        assert!(!capture.key_up(0x31, Modifiers::empty(), &mut out));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn controls_never_reach_text_and_long_text_is_split() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        capture.text("\u{1b}\r", &mut out);
        assert!(out.is_empty());
        capture.key_down(down(Key::Char('a'), 1, Modifiers::empty(), Some("a")), &mut out);
        let long = "x".repeat(MAX_KEY_TEXT_BYTES + 1);
        capture.text(&long, &mut out);
        assert_eq!(key(&out[0]), (&Key::Char('a'), KeyAction::Press, ""));
        assert_eq!(out[1], InputEvent::Text(long));
        assert!(capture.key_up(1, Modifiers::empty(), &mut out));
        for event in &out {
            assert_eq!(event.validate(), Ok(()));
        }
    }

    #[test]
    fn losing_the_focus_releases_every_held_key() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        capture.key_down(down(Key::Char('w'), 1, Modifiers::empty(), Some("w")), &mut out);
        capture.text("w", &mut out);
        capture.key_down(down(Key::Named(NamedKey::Up), 2, Modifiers::empty(), None), &mut out);
        // A key still waiting for its text is not held: it was never sent.
        capture.key_down(down(Key::Char('^'), 3, Modifiers::empty(), Some("^")), &mut out);
        out.clear();
        capture.focus_lost(&mut out);
        let keys: Vec<_> = out.iter().map(key).collect();
        assert_eq!(
            keys,
            vec![
                (&Key::Char('w'), KeyAction::Release, ""),
                (&Key::Named(NamedKey::Up), KeyAction::Release, ""),
            ]
        );
        assert!(!capture.key_up(1, Modifiers::empty(), &mut out));
    }

    #[test]
    fn a_repeat_is_sent_as_a_repeat_and_released_once() {
        let mut capture = KeyCapture::default();
        let mut out = Vec::new();
        capture.key_down(down(Key::Char('a'), 1, Modifiers::empty(), Some("a")), &mut out);
        capture.text("a", &mut out);
        let mut repeat = down(Key::Char('a'), 1, Modifiers::empty(), Some("a"));
        repeat.repeat = true;
        capture.key_down(repeat, &mut out);
        capture.text("a", &mut out);
        capture.key_up(1, Modifiers::empty(), &mut out);
        let actions: Vec<_> = out.iter().map(|event| key(event).1).collect();
        assert_eq!(actions, vec![KeyAction::Press, KeyAction::Repeat, KeyAction::Release]);
    }
}
