//! Wire → view conversions. Everything here validates and bounds: a peer that is newer,
//! older, or faulty gets a typed error, a capped value, or a block marked unreadable, never a
//! panic and never an allocation larger than the limits of [`super::types`].

use std::borrow::Cow;

use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandMeta, DocumentId, EnvPath, ExitInfo, Timestamp,
};
use console_protocol::convert::{lifecycle_from_wire, trust_from_wire};
use console_protocol::pb;

use super::types::{
    BlockView, ColorData, CursorData, CursorShapeData, MAX_ALT_SCREEN_ROWS, MAX_COMMAND_BYTES,
    MAX_FALLBACK_TEXT_BYTES, MAX_KIND_ID_BYTES, MAX_PATH_BYTES, MAX_ROW_BYTES, RowData, RunData,
    Truncated, VerificationLostReason, ViewError,
};

/// Reads a document id.
pub(super) fn document_id(bytes: &[u8]) -> Result<DocumentId, ViewError> {
    DocumentId::from_bytes(bytes)
        .map_err(|source| ViewError::BadId { field: "document_id", source })
}

/// Reads a required block id.
pub(super) fn block_id(field: &'static str, bytes: &[u8]) -> Result<BlockId, ViewError> {
    BlockId::from_bytes(bytes).map_err(|source| ViewError::BadId { field, source })
}

/// Reads a block id that is empty when absent.
pub(super) fn opt_block_id(
    field: &'static str,
    bytes: &[u8],
) -> Result<Option<BlockId>, ViewError> {
    if bytes.is_empty() { Ok(None) } else { block_id(field, bytes).map(Some) }
}

/// The longest prefix of `text` that is at most `max` bytes and ends on a character
/// boundary, and whether anything was cut.
fn clip(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Reads a block's fallback text (contract C-1.5, spec §8.2): `None` when the daemon sent
/// none. The contract allows 4,096 bytes and no control characters except newline and tab;
/// a text that does not keep to it is made to: cut to [`MAX_FALLBACK_TEXT_BYTES`] on a
/// character boundary (before anything else, so that an oversized text costs no more than
/// the limit), and every other control character is taken out. Returns the text and whether
/// it is not what was sent.
pub(super) fn fallback_text(info: &pb::BlockInfo) -> (Option<Box<str>>, bool) {
    let Some(text) = info.fallback_text.as_deref() else { return (None, false) };
    let (text, cut) = clip(text, MAX_FALLBACK_TEXT_BYTES);
    let allowed = |c: char| !c.is_control() || c == '\n' || c == '\t';
    if text.chars().all(allowed) {
        return (Some(text.into()), cut);
    }
    let clean: String = text.chars().filter(|c| allowed(*c)).collect();
    (Some(clean.into_boxed_str()), true)
}

/// Reads a `BlockInfo`. Only an id that is not an id is an error: without it the view
/// cannot tell which block is meant.
///
/// Everything else degrades the one block (spec §8.2), not the message:
/// - an unknown kind is kept (`kind == None`);
/// - an unknown trust value is `Unverified` (and the view stores no `Verified` at all once
///   the session lost its verified channel: the caller clamps it);
/// - a lifecycle this build does not know, or command metadata that contradicts itself,
///   marks the block `unreadable`: it is shown as an Error block, with lifecycle
///   `Interrupted` and without the contradictory exit status;
/// - strings over their limits are cut or dropped and flagged in `truncated`.
///
/// The fallback text is not part of the `BlockView` (see [`block`]); only its flag is.
#[cfg(test)]
pub(super) fn block_view(info: &pb::BlockInfo) -> Result<BlockView, ViewError> {
    block(info).map(|(view, _)| view)
}

/// Reads a `BlockInfo` and its fallback text ([`fallback_text`]).
pub(super) fn block(info: &pb::BlockInfo) -> Result<(BlockView, Option<Box<str>>), ViewError> {
    let (fallback, changed) = fallback_text(info);
    let mut view = metadata(info)?;
    view.truncated.fallback_text = changed;
    Ok((view, fallback))
}

fn metadata(info: &pb::BlockInfo) -> Result<BlockView, ViewError> {
    let mut truncated = Truncated::default();
    let mut unreadable = false;
    let lifecycle = lifecycle_from_wire(info.lifecycle).unwrap_or_else(|_| {
        unreadable = true;
        BlockLifecycle::Interrupted
    });
    let command = info.command.as_ref().map(|meta| {
        // Copy only what is kept, so that an oversized string is never duplicated.
        let text = meta.command.as_deref().map(|text| clip(text, MAX_COMMAND_BYTES));
        truncated.command = text.is_some_and(|(_, cut)| cut);
        let cwd = meta.cwd.as_ref().filter(|cwd| {
            cwd.path.len() <= MAX_PATH_BYTES && cwd.wsl_distro.len() <= MAX_PATH_BYTES
        });
        truncated.cwd = meta.cwd.is_some() && cwd.is_none();
        let exit = match (meta.exit_code, meta.exit_unknown) {
            (Some(code), false) => Some(ExitInfo::Code(code)),
            (None, true) => Some(ExitInfo::Unknown),
            (None, false) => None,
            // Both an exit code and "no exit code was received": nothing is inferred.
            (Some(_), true) => {
                unreadable = true;
                None
            }
        };
        Box::new(CommandMeta {
            command: text.map(|(text, _)| text.to_owned()),
            cwd: cwd.cloned().map(EnvPath::from),
            started_at: meta.started_ms.map(Timestamp),
            ended_at: meta.ended_ms.map(Timestamp),
            exit,
        })
    });
    // An unreadable block is shown as an Error block whatever its kind.
    let kind = BlockKind::from_id(&info.kind);
    // A known kind borrows its static id: no allocation per block.
    let kind_id = match kind {
        Some(kind) => Cow::Borrowed(kind.id()),
        None => {
            let (id, cut) = clip(&info.kind, MAX_KIND_ID_BYTES);
            truncated.kind = cut;
            Cow::Owned(id.to_owned())
        }
    };
    Ok(BlockView {
        id: block_id("block_id", &info.block_id)?,
        parent: opt_block_id("parent_id", &info.parent_id)?,
        kind: kind.filter(|_| !unreadable),
        kind_id,
        schema_version: info.schema_version,
        trust: trust_from_wire(info.trust),
        lifecycle,
        created_at: Timestamp(info.created_ms),
        updated_at: Timestamp(info.updated_ms),
        revision: info.revision,
        line_count: info.line_count,
        row_count: info.row_count,
        command,
        cursor: info.cursor.as_ref().map(cursor),
        truncated,
        unreadable,
    })
}

fn color(color: Option<&pb::Color>) -> ColorData {
    match color.and_then(|c| c.color.as_ref()) {
        // A palette has 256 entries; an index beyond it cannot be shown and reads as default.
        Some(pb::color::Color::Indexed(index)) => {
            u8::try_from(*index).map_or(ColorData::Default, ColorData::Indexed)
        }
        Some(pb::color::Color::Rgb(rgb)) => {
            let [_, r, g, b] = rgb.to_be_bytes();
            ColorData::Rgb(r, g, b)
        }
        None => ColorData::Default,
    }
}

/// Bytes a wire row will hold once converted: its text plus its style runs.
pub(super) fn row_bytes(row: &pb::Row) -> usize {
    row.text.len().saturating_add(row.runs.len().saturating_mul(size_of::<RunData>()))
}

/// Reads a row. Refuses one of more than [`MAX_ROW_BYTES`]; every number is clamped.
pub(super) fn row(row: &pb::Row) -> Result<RowData, ViewError> {
    let bytes = row_bytes(row);
    if bytes > MAX_ROW_BYTES {
        return Err(ViewError::RowTooLarge(bytes));
    }
    Ok(RowData {
        text: row.text.clone(),
        runs: row
            .runs
            .iter()
            .map(|run| RunData {
                cells: u16::try_from(run.cells).unwrap_or(u16::MAX),
                fg: color(run.fg.as_ref()),
                bg: color(run.bg.as_ref()),
                attrs: run.attrs,
                hyperlink: run.hyperlink,
            })
            .collect(),
        soft_wrapped: row.soft_wrapped,
    })
}

/// Reads rows, refusing them all when one is too large.
pub(super) fn rows(rows: &[pb::Row]) -> Result<Vec<RowData>, ViewError> {
    rows.iter().map(row).collect()
}

/// Reads why verification was lost (contract C-1.3). A value this build does not know is
/// `Unspecified`: the labels are withdrawn all the same, only the explanation is missing.
pub(super) fn lost_reason(reason: i32) -> VerificationLostReason {
    match pb::VerificationLostReason::try_from(reason) {
        Ok(pb::VerificationLostReason::ConflictingHello) => {
            VerificationLostReason::ConflictingHello
        }
        Ok(pb::VerificationLostReason::InvalidHello) => VerificationLostReason::InvalidHello,
        // `Revoked` is never sent in a `verification_lost` op (contract C-1.5: nothing was
        // ever verified, so there is nothing to withdraw). A daemon that sends it anyway is
        // treated like one that gives no reason: the labels are withdrawn all the same.
        Ok(pb::VerificationLostReason::Unspecified | pb::VerificationLostReason::Revoked)
        | Err(_) => VerificationLostReason::Unspecified,
    }
}

/// A subscription window (spec §6.5), as the view keeps it and as the wire carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Window {
    /// The newest `n` blocks.
    Tail(u32),
    /// A fixed block range, inclusive.
    Range(BlockId, BlockId),
}

/// Reads a window. `None` for the empty window: no tail and no block named (the default
/// message), which a daemon answers when a request names no block it holds (contract C-1.4).
/// Only an id that is not an id is an error.
pub(super) fn window(window: &pb::ViewportWindow) -> Result<Option<Window>, ViewError> {
    if window.follow_tail {
        return Ok(Some(Window::Tail(window.tail_blocks)));
    }
    if window.first_block.is_empty() && window.last_block.is_empty() {
        return Ok(None);
    }
    Ok(Some(Window::Range(
        block_id("window.first_block", &window.first_block)?,
        block_id("window.last_block", &window.last_block)?,
    )))
}

/// Writes a window.
pub(super) fn window_message(window: Window) -> pb::ViewportWindow {
    match window {
        Window::Tail(blocks) => pb::ViewportWindow {
            first_block: Vec::new(),
            last_block: Vec::new(),
            follow_tail: true,
            tail_blocks: blocks,
        },
        Window::Range(first, last) => pb::ViewportWindow {
            first_block: first.to_bytes().to_vec(),
            last_block: last.to_bytes().to_vec(),
            follow_tail: false,
            tail_blocks: 0,
        },
    }
}

/// Reads a cursor. A `screen_first_row` past `row` contradicts it and is dropped (contract
/// C-1.6); the cursor is kept. The caller counts what is dropped ([`dropped_first_rows`]).
pub(super) fn cursor(cursor: &pb::Cursor) -> CursorData {
    let shape = match pb::CursorShape::try_from(cursor.shape) {
        Ok(pb::CursorShape::Bar) => CursorShapeData::Bar,
        Ok(pb::CursorShape::Underline) => CursorShapeData::Underline,
        Ok(pb::CursorShape::Block) | Err(_) => CursorShapeData::Block,
    };
    CursorData {
        col: cursor.col,
        row: cursor.row,
        shape,
        visible: cursor.visible,
        screen_first_row: cursor.screen_first_row.filter(|first| *first <= cursor.row),
    }
}

/// True when [`cursor`] drops the cursor's `screen_first_row`.
fn first_row_dropped(cursor: Option<&pb::Cursor>) -> bool {
    cursor.is_some_and(|cursor| cursor.screen_first_row.is_some_and(|first| first > cursor.row))
}

/// How many of `blocks`' cursors and of the alt screen's cursor have a `screen_first_row`
/// that [`cursor`] drops: a snapshot page.
pub(super) fn dropped_in_page(blocks: &[pb::BlockInfo], alt: Option<&pb::AltScreenDelta>) -> u64 {
    let blocks = blocks.iter().filter(|info| first_row_dropped(info.cursor.as_ref())).count();
    blocks as u64 + u64::from(first_row_dropped(alt.and_then(|alt| alt.cursor.as_ref())))
}

/// How many cursors of a delta's ops have a `screen_first_row` that [`cursor`] drops.
pub(super) fn dropped_first_rows(delta: &pb::DocumentDelta) -> u64 {
    use pb::document_op::Op as Wire;
    let cursors = delta.ops.iter().filter_map(|op| match op.op.as_ref()? {
        Wire::BlockOpened(opened) => opened.block.as_ref()?.cursor.as_ref(),
        Wire::BlockChanged(info) => info.cursor.as_ref(),
        Wire::Rows(rows) => rows.cursor.as_ref(),
        Wire::AltScreen(alt) => alt.cursor.as_ref(),
        Wire::BlockRemoved(_) | Wire::VerificationLost(_) | Wire::ScrollBlockToTop(_) => None,
    });
    cursors.filter(|cursor| first_row_dropped(Some(cursor))).count() as u64
}

/// A validated change to the alt screen.
#[derive(Debug)]
pub(super) struct AltPatch {
    pub cols: u32,
    pub rows: u32,
    pub first_row: u32,
    pub changed: Vec<RowData>,
    pub cursor: Option<CursorData>,
}

/// Reads an alt-screen delta: `None` when it says the alt screen is off. Refuses a screen of
/// more than [`MAX_ALT_SCREEN_ROWS`] rows, rows outside the screen, and a row of more than
/// [`MAX_ROW_BYTES`].
pub(super) fn alt_screen(alt: &pb::AltScreenDelta) -> Result<Option<AltPatch>, ViewError> {
    if !alt.active {
        return Ok(None);
    }
    if alt.rows > MAX_ALT_SCREEN_ROWS {
        return Err(ViewError::AltScreenTooLarge(alt.rows));
    }
    let end = u64::from(alt.first_row) + alt.changed_rows.len() as u64;
    if end > u64::from(alt.rows) {
        return Err(ViewError::RowsOutOfRange {
            first_row: u64::from(alt.first_row),
            rows: alt.changed_rows.len(),
            limit: u64::from(alt.rows),
        });
    }
    Ok(Some(AltPatch {
        cols: alt.cols,
        rows: alt.rows,
        first_row: alt.first_row,
        changed: rows(&alt.changed_rows)?,
        cursor: alt.cursor.as_ref().map(cursor),
    }))
}
