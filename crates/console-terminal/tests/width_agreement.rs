//! The width and grapheme rules of `console-text` (used by the GUI to wrap finished output)
//! equal the emulator's cell widths (spec §8.2: "wrapped finished output and live screens agree
//! on cell widths"), over combining marks, emoji ZWJ sequences, East Asian wide characters, and
//! ambiguous-width characters.

use console_terminal::{DefaultScreen, Emulator, ScreenOptions};

/// One cluster per entry, with a label for the failure message.
const CORPUS: &[(&str, &str)] = &[
    // ASCII and Latin.
    ("ascii", "a"),
    ("tilde", "~"),
    ("precomposed e acute", "é"),
    ("sharp s", "ß"),
    ("no-break space", "\u{a0}"),
    // Combining marks.
    ("e + acute", "e\u{301}"),
    ("a + grave + acute", "a\u{300}\u{301}"),
    ("wide base + mark", "日\u{301}"),
    ("hangul jamo L V T", "\u{1100}\u{1161}\u{11a8}"),
    ("devanagari conjunct", "\u{915}\u{94d}\u{937}"),
    ("thai above vowel", "\u{e01}\u{e34}"),
    // Emoji and ZWJ sequences.
    ("smiling face", "🙂"),
    ("family zwj", "👨\u{200d}👩\u{200d}👧"),
    ("woman technologist", "👩\u{200d}💻"),
    ("thumbs up skin tone", "👍\u{1f3fd}"),
    ("flag germany", "🇩🇪"),
    ("heart + vs16", "\u{2764}\u{fe0f}"),
    ("airplane + vs16", "\u{2708}\u{fe0f}"),
    ("keycap one", "1\u{fe0f}\u{20e3}"),
    ("white smiling face text", "\u{263a}"),
    ("watch (wide by default)", "\u{231a}"),
    // East Asian wide and fullwidth.
    ("ideograph", "日"),
    ("ideograph two", "本"),
    ("hangul syllable", "한"),
    ("fullwidth A", "Ａ"),
    ("ideographic space", "\u{3000}"),
    ("ideographic full stop", "。"),
    ("halfwidth katakana", "ｱ"),
    ("hiragana", "あ"),
    // Ambiguous width (narrow in a non-CJK terminal).
    ("plus-minus", "±"),
    ("degree", "°"),
    ("greek alpha", "α"),
    ("cyrillic zhe", "Ж"),
    ("box drawing light horizontal", "─"),
    ("circled digit one", "①"),
    ("section sign", "§"),
    // Zero-width characters inside text.
    ("zero width space", "\u{200b}"),
    ("byte order mark", "\u{feff}"),
    ("lone combining acute", "\u{301}"),
    ("lone zero width joiner", "\u{200d}"),
    ("lone zero width non-joiner", "\u{200c}"),
];

fn screen(cols: u16, rows: u16) -> Emulator<DefaultScreen> {
    Emulator::new(cols, rows, ScreenOptions::default()).expect("the backend creates a screen")
}

/// The cells the emulator spends on `text` on the first row of a wide screen.
fn emulator_cells(text: &str) -> usize {
    let mut emulator = screen(40, 3);
    emulator.feed_all(text.as_bytes());
    emulator.row(0).cells()
}

#[test]
fn console_text_widths_equal_the_emulators_for_single_clusters() {
    let mut disagreements = Vec::new();
    for (label, text) in CORPUS {
        let ours = usize::try_from(console_text::text_cells(text)).expect("small");
        let theirs = emulator_cells(text);
        if ours != theirs {
            disagreements.push(format!("{label} {text:?}: console-text {ours}, emulator {theirs}"));
        }
    }
    assert!(disagreements.is_empty(), "width disagreements:\n{}", disagreements.join("\n"));
}

#[test]
fn every_corpus_entry_is_one_cluster_for_console_text() {
    let many: Vec<_> = CORPUS
        .iter()
        .filter(|(_, text)| console_text::clusters(text).count() != 1)
        .map(|(label, _)| *label)
        .collect();
    assert!(many.is_empty(), "split into several clusters: {many:?}");
}

#[test]
fn console_text_widths_equal_the_emulators_for_a_mixed_line() {
    let line: String = CORPUS.iter().map(|(_, text)| *text).collect::<Vec<_>>().join("|");
    let mut emulator = screen(400, 3);
    emulator.feed_all(line.as_bytes());
    let theirs = emulator.row(0).cells();
    let ours = usize::try_from(console_text::text_cells(&line)).expect("small");
    assert_eq!(ours, theirs, "the whole corpus on one row");
}

#[test]
fn wrapping_at_a_width_puts_every_cluster_where_the_emulator_does() {
    // A wide cluster that does not fit in the last column starts the next row in both.
    let text = "ab日本語e\u{301}cd🙂ef👨\u{200d}👩gh";
    for cols in [5u16, 6, 7, 10] {
        let mut emulator = screen(cols, 20);
        emulator.feed_all(text.as_bytes());
        let theirs: Vec<String> = (0..20)
            .map(|row| emulator.row(row).text.trim_end().to_owned())
            .filter(|row| !row.is_empty())
            .collect();
        let ours: Vec<String> = console_text::wrap(text, u32::from(cols))
            .iter()
            .map(|row| text[row.bytes.clone()].to_owned())
            .collect();
        assert_eq!(ours, theirs, "rows at {cols} columns");
    }
}
