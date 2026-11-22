//! Recognized output (spec §9.3, F-029): a finished run whose whole output is valid JSON,
//! CSV/TSV, or Markdown, and at most [`MAX_RECOGNIZED_BYTES`], is offered a rendered view:
//! "view as table" or "view as Markdown". GPUI-free.
//!
//! * **Only whole, finished output** ([`may_recognize`]): a run still running, output of which
//!   retention removed lines, and output over the bound are never looked at. Output the window
//!   holds whole (its lines are in the pane's cache) is recognized from there; output it has not
//!   loaded is fetched whole, outside the line cache, only when its first line could begin one
//!   of the formats ([`worth_fetching`]).
//! * **Local and presentation-only.** The window reads the output it fetched; the daemon's
//!   output is not changed, and the plain output stays the default view. [`recognize`] runs off
//!   the window's thread.
//! * **One set of readers.** JSON, CSV, and TSV become tables with `console-crop`'s readers, the
//!   ones `console show` uses (M3 plan decision 8); Markdown is rendered by the one renderer of
//!   Markdown cells and items ([`crate::markdown`]).
//!
//! What counts as each (first that applies):
//!
//! | Format | Recognized when |
//! |---|---|
//! | JSON | the text, trimmed, starts with `{` or `[`, is valid JSON, and is tabular (`console_crop::table::read_json`) |
//! | TSV | it holds a tab, and every record (RFC 4180 quoting) has the same number of fields, at least 2, in at least 2 records |
//! | CSV | the same with commas |
//! | Markdown | it has an ATX heading (`# …`), a fenced code block, a pipe table, or an inline link |
//!
//! Output that is only paragraphs is plain text, not Markdown: every text would otherwise be.

use console_crop::table::{read_delimited, read_json};
use console_domain::output::OutputSize;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};

use super::table::TableView;

/// The most output a rendered view is offered for, in bytes *(tunable; spec §9.3: 10 MB)*.
pub const MAX_RECOGNIZED_BYTES: u64 = 10_000_000;

/// What a run's output was recognized as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// JSON: an array of objects, arrays or values, or an object.
    Json,
    /// Comma-separated values.
    Csv,
    /// Tab-separated values.
    Tsv,
    /// Markdown.
    Markdown,
}

impl Format {
    /// What the cell's switch offers: "View as table" or "View as Markdown".
    #[must_use]
    pub fn offer(self) -> &'static str {
        match self {
            Format::Json | Format::Csv | Format::Tsv => "View as table",
            Format::Markdown => "View as Markdown",
        }
    }

    /// The format's name, as the switch and a screen reader say it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Format::Json => "JSON",
            Format::Csv => "CSV",
            Format::Tsv => "TSV",
            Format::Markdown => "Markdown",
        }
    }
}

/// A rendered view of a run's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Recognized {
    /// A table read from JSON, CSV, or TSV.
    Table {
        /// What it was read from.
        format: Format,
        /// The table.
        table: TableView,
    },
    /// Markdown: the output itself, rendered at the pane's width by the caller.
    Markdown {
        /// The output.
        source: String,
    },
}

impl Recognized {
    /// What it was recognized as.
    #[must_use]
    pub fn format(&self) -> Format {
        match self {
            Recognized::Table { format, .. } => *format,
            Recognized::Markdown { .. } => Format::Markdown,
        }
    }
}

/// Whether the output of a run is looked at: the run has finished, nothing of its output was
/// removed, it has some, and it is at most [`MAX_RECOGNIZED_BYTES`] (spec §9.3).
#[must_use]
pub fn may_recognize(finished: bool, size: &OutputSize) -> bool {
    finished && size.first_line == 0 && size.lines > 0 && size.bytes <= MAX_RECOGNIZED_BYTES
}

/// Whether output whose first line is `first` may be one of the formats: output the window has
/// not loaded whole is fetched to be recognized only then, so that plain output of megabytes is
/// not read for nothing (spec §10.3). Output the window holds whole is always looked at.
#[must_use]
pub fn worth_fetching(first: &str) -> bool {
    let first = first.trim_start();
    first.starts_with(['{', '[', '#', '|', '`', '>', '-', '*'])
        || first.contains([',', '\t'])
        || first.contains("](")
}

/// What `text`, a run's whole output, is (module documentation); `None` for plain text and for
/// text over [`MAX_RECOGNIZED_BYTES`].
#[must_use]
pub fn recognize(text: &str) -> Option<Recognized> {
    if text.len() as u64 > MAX_RECOGNIZED_BYTES || text.trim().is_empty() {
        return None;
    }
    let trimmed = text.trim_start();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(table) = read_json(text)
    {
        return Some(Recognized::Table {
            format: Format::Json,
            table: TableView::from_table(table),
        });
    }
    for (format, delimiter) in [(Format::Tsv, '\t'), (Format::Csv, ',')] {
        if text.contains(delimiter)
            && uniform_records(text, delimiter)
            && let Ok(table) = read_delimited(text, delimiter)
        {
            return Some(Recognized::Table { format, table: TableView::from_table(table) });
        }
    }
    is_markdown(text).then(|| Recognized::Markdown { source: text.to_owned() })
}

/// Whether every record of `text` (RFC 4180: a field in double quotes may hold the delimiter,
/// line breaks, and doubled quotes) has the same number of fields, at least 2, in at least 2
/// records, with every quote closed. Line breaks at the very end are no record.
fn uniform_records(text: &str, delimiter: char) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).trim_end_matches(['\r', '\n']);
    let mut expected: Option<usize> = None;
    let (mut fields, mut records) = (1usize, 0usize);
    let (mut quoted, mut field_start) = (false, true);
    let mut end_record = |fields: usize| -> bool {
        records += 1;
        match expected {
            None => {
                expected = Some(fields);
                true
            }
            Some(n) => n == fields,
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    quoted = false;
                }
            }
            continue;
        }
        match c {
            '"' if field_start => {
                quoted = true;
                field_start = false;
            }
            c if c == delimiter => {
                fields += 1;
                field_start = true;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !end_record(fields) {
                    return false;
                }
                fields = 1;
                field_start = true;
            }
            _ => field_start = false,
        }
    }
    !quoted && end_record(fields) && records >= 2 && expected.is_some_and(|n| n >= 2)
}

/// Whether `text` has Markdown structure (module documentation).
fn is_markdown(text: &str) -> bool {
    let parser = Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter();
    for (event, range) in parser {
        let structure = match event {
            Event::Start(Tag::Heading { .. }) => {
                text.get(range).is_some_and(|heading| heading.trim_start().starts_with('#'))
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_)))
            | Event::Start(Tag::Table(_)) => true,
            Event::Start(Tag::Link { dest_url, .. }) => !dest_url.is_empty(),
            _ => false,
        };
        if structure {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn format(text: &str) -> Option<Format> {
        recognize(text).map(|recognized| recognized.format())
    }

    #[test]
    fn json_csv_tsv_and_markdown_are_recognized() {
        assert_eq!(
            format(r#"[{"name":"parse","ms":12.4},{"name":"render","ms":8.1}]"#),
            Some(Format::Json)
        );
        assert_eq!(format("{\n  \"a\": 1,\n  \"b\": 2\n}\n"), Some(Format::Json));
        assert_eq!(format("name,duration_ms\nparse,12.4\nrender,8.1\n"), Some(Format::Csv));
        assert_eq!(format("name\tms\r\nparse\t12.4\r\n"), Some(Format::Tsv));
        assert_eq!(format("\"a,b\",c\n\"x\ny\",z\n"), Some(Format::Csv), "quoted fields");
        assert_eq!(format("# Title\n\nSome text.\n"), Some(Format::Markdown));
        assert_eq!(format("```\ncode\n```\n"), Some(Format::Markdown));
        assert_eq!(format("| a | b |\n|---|---|\n| 1 | 2 |\n"), Some(Format::Markdown));
        assert_eq!(format("See [the docs](https://example.com).\n"), Some(Format::Markdown));
        let Some(Recognized::Table { table, .. }) = recognize("a,b\n1,2\n3,4\n") else {
            panic!("a table")
        };
        assert_eq!((table.column_count(), table.row_count()), (2, 2));
    }

    #[test]
    fn plain_text_is_not_recognized() {
        for text in [
            "",
            "   \n",
            "hello world\n",
            "Hello, world\nand more text\n",
            "a,b\n1,2,3\n",
            "one,line\n",
            "a,b\n\n1,2\n",
            "\"unclosed,b\nc,d\n",
            "Name   Value\n----   -----\nA      1\n",
            "[not json\n",
            "42\n",
            "\"just a string\"\n",
        ] {
            assert_eq!(format(text), None, "{text:?}");
        }
    }

    #[test]
    fn only_whole_finished_output_within_the_bound_is_looked_at() {
        let size = |lines, bytes, first_line| OutputSize {
            lines,
            bytes,
            first_line,
            ..OutputSize::default()
        };
        assert!(may_recognize(true, &size(3, 100, 0)));
        assert!(may_recognize(true, &size(3, MAX_RECOGNIZED_BYTES, 0)));
        assert!(!may_recognize(false, &size(3, 100, 0)), "a run in progress");
        assert!(!may_recognize(true, &size(3, MAX_RECOGNIZED_BYTES + 1, 0)), "over 10 MB");
        assert!(!may_recognize(true, &size(3, 100, 1)), "lines removed");
        assert!(!may_recognize(true, &size(0, 0, 0)), "no output");
    }

    #[test]
    fn only_a_promising_first_line_makes_output_worth_fetching() {
        for first in ["[", "  {", "name,ms", "a\tb", "# Title", "| a | b |", "```", "see [x](y)"] {
            assert!(worth_fetching(first), "{first:?}");
        }
        for first in ["0 hay", "Directory: C:\\src", "", "hello world"] {
            assert!(!worth_fetching(first), "{first:?}");
        }
    }

    #[test]
    fn text_over_the_bound_is_not_recognized() {
        let row = "1,2\n";
        let text =
            "a,b\n".to_owned() + &row.repeat((MAX_RECOGNIZED_BYTES as usize / row.len()) + 1);
        assert_eq!(format(&text), None);
    }

    proptest! {
        /// Random text, random CSV-like text, and random Markdown: recognizing never panics, and a
        /// table it gives has rows.
        #[test]
        fn random_output_never_panics(
            text in "\\PC{0,200}",
            cells in proptest::collection::vec("[a-z0-9 ,\"\t\n#|\\[\\]()`*-]{0,8}", 0..40),
        ) {
            let _ = recognize(&text);
            let joined = cells.join(",");
            if let Some(Recognized::Table { table, .. }) = recognize(&joined) {
                prop_assert!(table.column_count() >= 1);
            }
            let markdown = cells.join("\n");
            let _ = recognize(&markdown);
        }
    }
}
