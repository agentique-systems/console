//! Wire → view conversions. Everything here validates and bounds: a peer that is newer,
//! older, or faulty gets a typed error or a capped value, never a panic and never an
//! allocation larger than the limits of [`super::types`].

use std::borrow::Cow;

use console_domain::{BlockId, BlockKind, CommandMeta, DocumentId, Timestamp};
use console_protocol::convert::{lifecycle_from_wire, trust_from_wire};
use console_protocol::pb;

use super::types::{
    BlockView, ColorData, CursorData, CursorShapeData, MAX_ALT_SCREEN_ROW_BYTES,
    MAX_ALT_SCREEN_ROWS, MAX_COMMAND_BYTES, MAX_KIND_ID_BYTES, MAX_PATH_BYTES, RowData, RunData,
    ViewError,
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

/// Reads a `BlockInfo`. An unknown kind is kept (`kind == None`); an unknown trust value is
/// `Unverified`; an unknown lifecycle or contradictory command metadata is an error. Strings
/// over their limits are cut or dropped and the block is marked `truncated`.
pub(super) fn block_view(info: &pb::BlockInfo) -> Result<BlockView, ViewError> {
    let mut truncated = false;
    let kind = BlockKind::from_id(&info.kind);
    // A known kind borrows its static id: no allocation per block.
    let kind_id = match kind {
        Some(kind) => Cow::Borrowed(kind.id()),
        None => {
            let (id, cut) = clip(&info.kind, MAX_KIND_ID_BYTES);
            truncated |= cut;
            Cow::Owned(id.to_owned())
        }
    };
    let command = match &info.command {
        Some(meta) => {
            // Copy only what is kept, so that an oversized string is never duplicated.
            let text = meta.command.as_deref().map(|text| clip(text, MAX_COMMAND_BYTES));
            truncated |= text.is_some_and(|(_, cut)| cut);
            let cwd = meta.cwd.as_ref().filter(|cwd| {
                cwd.path.len() <= MAX_PATH_BYTES && cwd.wsl_distro.len() <= MAX_PATH_BYTES
            });
            truncated |= meta.cwd.is_some() && cwd.is_none();
            let bounded = pb::CommandMeta {
                command: text.map(|(text, _)| text.to_owned()),
                cwd: cwd.cloned(),
                started_ms: meta.started_ms,
                ended_ms: meta.ended_ms,
                exit_code: meta.exit_code,
                exit_unknown: meta.exit_unknown,
            };
            let meta =
                CommandMeta::try_from(bounded).map_err(|_| ViewError::BadBlock("command"))?;
            Some(Box::new(meta))
        }
        None => None,
    };
    Ok(BlockView {
        id: block_id("block_id", &info.block_id)?,
        parent: opt_block_id("parent_id", &info.parent_id)?,
        kind,
        kind_id,
        schema_version: info.schema_version,
        trust: trust_from_wire(info.trust),
        lifecycle: lifecycle_from_wire(info.lifecycle)
            .map_err(|_| ViewError::BadBlock("lifecycle"))?,
        created_at: Timestamp(info.created_ms),
        updated_at: Timestamp(info.updated_ms),
        revision: info.revision,
        line_count: info.line_count,
        row_count: info.row_count,
        command,
        cursor: info.cursor.as_ref().map(cursor),
        truncated,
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

/// Reads a row. Cannot fail: text is already valid UTF-8 and every number is clamped.
pub(super) fn row(row: &pb::Row) -> RowData {
    RowData {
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
    }
}

/// Reads a cursor.
pub(super) fn cursor(cursor: &pb::Cursor) -> CursorData {
    let shape = match pb::CursorShape::try_from(cursor.shape) {
        Ok(pb::CursorShape::Bar) => CursorShapeData::Bar,
        Ok(pb::CursorShape::Underline) => CursorShapeData::Underline,
        Ok(pb::CursorShape::Block) | Err(_) => CursorShapeData::Block,
    };
    CursorData { col: cursor.col, row: cursor.row, shape, visible: cursor.visible }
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
/// [`MAX_ALT_SCREEN_ROW_BYTES`].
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
    for row in &alt.changed_rows {
        let bytes =
            row.text.len().saturating_add(row.runs.len().saturating_mul(size_of::<RunData>()));
        if bytes > MAX_ALT_SCREEN_ROW_BYTES {
            return Err(ViewError::AltScreenRowTooLarge(bytes));
        }
    }
    Ok(Some(AltPatch {
        cols: alt.cols,
        rows: alt.rows,
        first_row: alt.first_row,
        changed: alt.changed_rows.iter().map(row).collect(),
        cursor: alt.cursor.as_ref().map(cursor),
    }))
}
