//! Engine types to wire types: rows, cursors, block metadata (contract C-1.2,
//! `session.proto`). Everything here bounds what it produces.

use console_domain::{CommandMeta, ExitInfo};
use console_protocol::pb;
use console_terminal::{Attrs, Color, CursorShape, CursorState, Row};
use prost::Message;

use super::source::BlockFacts;

/// Most bytes one wire row holds by the client's measure: its text plus
/// [`ROW_RUN_BYTES`] per style run. The client refuses a longer row (and with it the whole
/// message), so a longer row is cut at a run boundary: see [`row`].
pub const MAX_ROW_BYTES: usize = 64 * 1024;

/// What one style run counts against [`MAX_ROW_BYTES`].
pub const ROW_RUN_BYTES: usize = 20;

/// Longest command text sent in a `BlockInfo`, in bytes; a longer one is cut at a character
/// boundary. The client keeps no more.
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;

/// Most rows of an alt screen that are sent; the client refuses a taller screen. The VT
/// adapter's screens have at most 500 rows.
pub const MAX_ALT_SCREEN_ROWS: usize = 1024;

/// The largest index not above `at` that is a character boundary of `text`.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn color(color: Color) -> Option<pb::Color> {
    let color = match color {
        Color::Default => return None,
        Color::Indexed(index) => pb::color::Color::Indexed(u32::from(index)),
        Color::Rgb(r, g, b) => pb::color::Color::Rgb(u32::from_be_bytes([0, r, g, b])),
    };
    Some(pb::Color { color: Some(color) })
}

/// The wire attribute bits of `session.proto`: 1 bold, 2 italic, 4 underline (of any style),
/// 8 strikethrough, 16 inverse, 32 dim, 64 hidden.
fn attrs(attrs: Attrs) -> u32 {
    const UNDERLINES: [Attrs; 5] = [
        Attrs::UNDERLINE,
        Attrs::DOUBLE_UNDERLINE,
        Attrs::CURLY_UNDERLINE,
        Attrs::DOTTED_UNDERLINE,
        Attrs::DASHED_UNDERLINE,
    ];
    let mut bits = 0;
    for (flag, bit) in [
        (Attrs::BOLD, 1),
        (Attrs::ITALIC, 2),
        (Attrs::STRIKEOUT, 8),
        (Attrs::INVERSE, 16),
        (Attrs::DIM, 32),
        (Attrs::HIDDEN, 64),
    ] {
        if attrs.contains(flag) {
            bits |= bit;
        }
    }
    if UNDERLINES.iter().any(|flag| attrs.contains(*flag)) {
        bits |= 4;
    }
    bits
}

/// A screen or history row as a wire `Row`: its text, one wire run per style run, and the
/// soft-wrap flag.
///
/// A row of more than [`MAX_ROW_BYTES`] (text plus [`ROW_RUN_BYTES`] per run) is cut after
/// the last run that fits. Such a row needs more than 60 bytes per cell at 1,000 columns:
/// long sequences of combining marks in every cell. The client would refuse it whole.
#[must_use]
pub fn row(row: &Row) -> pb::Row {
    let mut runs = Vec::with_capacity(row.runs.len());
    let mut text_end = row.text.len();
    if row.text.len().saturating_add(row.runs.len().saturating_mul(ROW_RUN_BYTES)) > MAX_ROW_BYTES {
        text_end = 0;
        for run in &row.runs {
            let end = (run.start as usize).saturating_add(run.len as usize);
            let used = end.saturating_add((runs.len() + 1).saturating_mul(ROW_RUN_BYTES));
            if end < text_end || end > row.text.len() || used > MAX_ROW_BYTES {
                break;
            }
            text_end = end;
            runs.push(run);
        }
    } else {
        runs.extend(row.runs.iter());
    }
    pb::Row {
        text: row.text[..floor_boundary(&row.text, text_end)].to_owned(),
        runs: runs
            .into_iter()
            .map(|run| pb::StyleRun {
                cells: u32::from(run.cells),
                fg: color(run.style.fg),
                bg: color(run.style.bg),
                attrs: attrs(run.style.attrs),
                hyperlink: 0,
            })
            .collect(),
        soft_wrapped: row.wrapped,
    }
}

/// A row with its encoded size, which is what budgets count.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SizedRow {
    pub row: pb::Row,
    pub bytes: usize,
}

impl SizedRow {
    pub(super) fn new(source: &Row) -> Self {
        let row = row(source);
        // The row's length prefix and field tag inside the message that carries it.
        let bytes = row.encoded_len() + 4;
        Self { row, bytes }
    }
}

/// A cursor at `row` of its row space, whose live screen begins at `screen_first_row` of the
/// same row space (contract C-1.6, spec §5.7, §7.4). A first row past `row` contradicts the
/// cursor and is left out: the client then reports no mouse events outside the alt screen.
#[must_use]
pub fn cursor(row: u64, screen_first_row: Option<u64>, state: &CursorState) -> pb::Cursor {
    let shape = match state.shape {
        CursorShape::Block => pb::CursorShape::Block,
        CursorShape::Bar => pb::CursorShape::Bar,
        CursorShape::Underline => pb::CursorShape::Underline,
    };
    pb::Cursor {
        col: u32::from(state.col),
        row,
        shape: shape as i32,
        visible: state.visible,
        screen_first_row: screen_first_row.filter(|first| *first <= row),
    }
}

fn command(meta: &CommandMeta) -> pb::CommandMeta {
    let text = meta.command.as_deref().map(|text| {
        // Only an oversized command is cut; the client keeps no more than this either.
        text[..floor_boundary(text, MAX_COMMAND_BYTES)].to_owned()
    });
    pb::CommandMeta {
        command: text,
        // A path that cannot travel (not UTF-8) is left out: nothing is invented for it.
        cwd: meta.cwd.as_ref().and_then(|cwd| pb::EnvPath::try_from(cwd).ok()),
        started_ms: meta.started_at.map(|at| at.0),
        ended_ms: meta.ended_at.map(|at| at.0),
        exit_code: match meta.exit {
            Some(ExitInfo::Code(code)) => Some(code),
            _ => None,
        },
        exit_unknown: meta.exit == Some(ExitInfo::Unknown),
    }
}

/// The `BlockInfo` of a block: its metadata, the revision the publisher announces for it, its
/// row count in the subscriber's row space, and the cursor when the block holds it.
#[must_use]
pub(super) fn block_info(
    facts: &BlockFacts,
    revision: u64,
    row_count: u64,
    cursor: Option<pb::Cursor>,
) -> pb::BlockInfo {
    pb::BlockInfo {
        block_id: facts.id.to_bytes().to_vec(),
        parent_id: facts.parent.map(|parent| parent.to_bytes().to_vec()).unwrap_or_default(),
        kind: facts.kind.id().to_owned(),
        schema_version: facts.schema_version,
        trust: pb::Trust::from(facts.trust) as i32,
        lifecycle: pb::BlockLifecycle::from(facts.lifecycle) as i32,
        created_ms: facts.created_at.0,
        updated_ms: facts.updated_at.0,
        revision,
        line_count: facts.line_count,
        row_count,
        command: facts.command.as_ref().map(command),
        cursor,
        // The kinds this publisher announces have their content in their rows (C-1.5).
        fallback_text: None,
    }
}

/// Bytes a `BlockInfo` takes in memory: the struct and every buffer it owns (block ids,
/// kind, command text up to [`MAX_COMMAND_BYTES`], working directory). For the byte budget of
/// held snapshots (spec §13.1).
#[must_use]
pub(super) fn info_bytes(info: &pb::BlockInfo) -> usize {
    let command = info.command.as_ref().map_or(0, |meta| {
        meta.command.as_ref().map_or(0, String::capacity)
            + meta.cwd.as_ref().map_or(0, |cwd| cwd.wsl_distro.capacity() + cwd.path.capacity())
    });
    std::mem::size_of::<pb::BlockInfo>()
        + info.block_id.capacity()
        + info.parent_id.capacity()
        + info.kind.capacity()
        + info.fallback_text.as_ref().map_or(0, String::capacity)
        + command
}

/// Encoded size of a message as an op of a delta or an entry of a page.
pub(super) fn op_bytes(message: &impl Message) -> usize {
    message.encoded_len() + 8
}

#[cfg(test)]
mod tests {
    use console_terminal::{Style, StyleRun};

    use super::*;

    fn run(start: u32, len: u32, cells: u16, style: Style) -> StyleRun {
        StyleRun { start, len, cells, wide: false, style }
    }

    #[test]
    fn a_row_keeps_its_text_runs_and_wrap_flag() {
        let bold = Style { fg: Color::Indexed(3), bg: Color::Rgb(1, 2, 3), attrs: Attrs::BOLD };
        let source = Row {
            text: "ab\u{4e2d}".into(),
            runs: vec![
                run(0, 2, 2, Style::default()),
                StyleRun { start: 2, len: 3, cells: 2, wide: true, style: bold },
            ],
            wrapped: true,
        };
        let wire = row(&source);
        assert_eq!(wire.text, "ab\u{4e2d}");
        assert!(wire.soft_wrapped);
        assert_eq!(wire.runs.len(), 2);
        assert_eq!((wire.runs[0].cells, wire.runs[0].attrs), (2, 0));
        assert_eq!(wire.runs[0].fg, None);
        assert_eq!(wire.runs[1].cells, 2);
        assert_eq!(wire.runs[1].attrs, 1);
        assert_eq!(wire.runs[1].fg, Some(pb::Color { color: Some(pb::color::Color::Indexed(3)) }));
        assert_eq!(
            wire.runs[1].bg,
            Some(pb::Color { color: Some(pb::color::Color::Rgb(0x0001_0203)) })
        );
    }

    #[test]
    fn every_attribute_maps_to_its_wire_bit() {
        let mut all = Attrs::empty();
        for flag in [
            Attrs::BOLD,
            Attrs::ITALIC,
            Attrs::CURLY_UNDERLINE,
            Attrs::STRIKEOUT,
            Attrs::INVERSE,
            Attrs::DIM,
            Attrs::HIDDEN,
        ] {
            all.insert(flag);
        }
        assert_eq!(attrs(all), 127);
        assert_eq!(attrs(Attrs::DOUBLE_UNDERLINE), 4);
        assert_eq!(attrs(Attrs::empty()), 0);
    }

    #[test]
    fn an_oversized_row_is_cut_at_a_run_boundary_within_the_limit() {
        // 1,000 cells of a base character with 32 combining marks: 65 bytes per cell.
        let cluster = format!("e{}", "\u{301}".repeat(32));
        let mut source = Row::default();
        for _ in 0..1000 {
            let start = source.text.len() as u32;
            source.text.push_str(&cluster);
            source.runs.push(run(start, cluster.len() as u32, 1, Style::default()));
        }
        assert!(source.text.len() + source.runs.len() * ROW_RUN_BYTES > MAX_ROW_BYTES);
        let wire = row(&source);
        assert!(wire.text.len() + wire.runs.len() * ROW_RUN_BYTES <= MAX_ROW_BYTES);
        assert!(!wire.runs.is_empty());
        assert_eq!(wire.text.len(), wire.runs.len() * cluster.len(), "cut between clusters");
    }

    #[test]
    fn a_row_whose_runs_are_broken_never_panics_and_stays_within_the_limit() {
        let text = "\u{4e2d}".repeat(40_000);
        let runs = vec![
            run(0, 1, 1, Style::default()),
            run(u32::MAX, u32::MAX, 1, Style::default()),
            run(2, 100_000, 1, Style::default()),
        ];
        let wire = row(&Row { text, runs, wrapped: false });
        assert!(wire.text.len() + wire.runs.len() * ROW_RUN_BYTES <= MAX_ROW_BYTES);
    }

    #[test]
    fn a_long_command_is_cut_at_a_character_boundary() {
        let meta = CommandMeta {
            command: Some("\u{e9}".repeat(MAX_COMMAND_BYTES)),
            ..CommandMeta::default()
        };
        let wire = command(&meta);
        let text = wire.command.expect("the command");
        assert_eq!(text.len(), MAX_COMMAND_BYTES);
        assert!(text.chars().all(|c| c == '\u{e9}'));
    }
}
