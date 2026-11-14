//! Wire → view conversions. Everything here validates: a peer that is newer, older, or
//! faulty gets a typed error, never a panic.

use std::borrow::Cow;

use console_domain::{BlockId, BlockKind, CommandMeta, DocumentId, Timestamp};
use console_protocol::convert::{lifecycle_from_wire, trust_from_wire};
use console_protocol::pb;

use super::types::{
    BlockView, ColorData, CursorData, CursorShapeData, RowData, RunData, ViewError,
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

/// Reads a `BlockInfo`. An unknown kind is kept (`kind == None`); an unknown trust value is
/// `Unverified`; an unknown lifecycle or contradictory command metadata is an error.
pub(super) fn block_view(info: &pb::BlockInfo) -> Result<BlockView, ViewError> {
    let kind = BlockKind::from_id(&info.kind);
    let command = match &info.command {
        Some(meta) => Some(Box::new(
            CommandMeta::try_from(meta.clone()).map_err(|_| ViewError::BadBlock("command"))?,
        )),
        None => None,
    };
    Ok(BlockView {
        id: block_id("block_id", &info.block_id)?,
        parent: opt_block_id("parent_id", &info.parent_id)?,
        kind,
        // A known kind borrows its static id: no allocation per block.
        kind_id: kind.map_or_else(|| Cow::Owned(info.kind.clone()), |k| Cow::Borrowed(k.id())),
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
