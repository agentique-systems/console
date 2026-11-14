//! Append-only storage of logical lines: text chunks, a 4-byte line index, and style runs.

use std::collections::HashMap;
use std::mem::size_of;

use console_terminal::{Row, Style};

use super::wrap::{LineRef, LineRuns, META_CLUSTER, META_STYLE_SHIFT, META_WIDE, RunRec};
use super::{CHUNK_MAX_LINES, CHUNK_TARGET_BYTES, HistoryMemory, HistoryOps, MAX_CLUSTER_BYTES};

/// Bit of a line entry: the content continues after the line without a line break (the line
/// was cut at the line-length limit).
const LINE_CONTINUES: u32 = 1 << 31;
/// Bit of a line entry: the line has stored runs.
const LINE_RICH: u32 = 1 << 30;
/// The end offset of the line's text in its chunk.
const LINE_END: u32 = LINE_RICH - 1;
/// Bit of [`RichLine::cells`]: the line holds a double-width cluster.
const RICH_WIDE: u32 = 1 << 31;

/// Largest number of distinct styles; a style beyond it is stored as the default style.
const MAX_STYLES: usize = (1 << (32 - META_STYLE_SHIFT)) - 2;
/// A repaired row is stored in pieces of at most this many bytes.
const REPAIR_PIECE: usize = 64 * 1024;
/// The scratch list of pieces is kept between rows up to this capacity.
const SCRATCH_KEEP: usize = 1024;
/// A seal retires the last chunk when it holds at least this much text ...
const SEAL_RETIRE_BYTES: usize = 4096;
/// ... or this many lines or runs.
const SEAL_RETIRE_ENTRIES: usize = 512;
/// A seal shrinks the style table only while it holds at most this many styles.
const SEAL_SMALL_STYLES: usize = 256;

/// The styles of a block, interned: a run stores a 30-bit id. Id 0 is the default style.
#[derive(Debug, Default)]
pub(super) struct StyleTable {
    styles: Vec<Style>,
    ids: HashMap<Style, u32>,
    last: Option<(Style, u32)>,
}

impl StyleTable {
    fn intern(&mut self, style: Style) -> u32 {
        if style == Style::default() {
            return 0;
        }
        if let Some((known, id)) = self.last
            && known == style
        {
            return id;
        }
        let id = match self.ids.get(&style) {
            Some(id) => *id,
            None => {
                if self.styles.len() >= MAX_STYLES {
                    return 0;
                }
                self.styles.push(style);
                // Bounded by `MAX_STYLES`.
                let id = self.styles.len() as u32;
                self.ids.insert(style, id);
                id
            }
        };
        self.last = Some((style, id));
        id
    }

    /// The style with this id; the default style for an unknown id.
    pub(super) fn get(&self, id: u32) -> Style {
        match id.checked_sub(1) {
            None => Style::default(),
            Some(index) => self.styles.get(index as usize).copied().unwrap_or_default(),
        }
    }

    /// Number of styles besides the default one.
    fn len(&self) -> usize {
        self.styles.len()
    }

    fn bytes(&self) -> usize {
        self.styles.capacity() * size_of::<Style>()
            + self.ids.capacity() * (size_of::<(Style, u32)>() + 1)
    }

    fn shrink(&mut self) {
        self.styles.shrink_to_fit();
        self.ids.shrink_to_fit();
    }
}

/// Index entry of a line that has stored runs: 12 bytes.
#[derive(Debug, Clone, Copy)]
struct RichLine {
    /// Index of the line in its chunk.
    line: u32,
    /// End of the line's runs in the chunk's run list.
    runs_end: u32,
    /// Display width in cells, and [`RICH_WIDE`].
    cells: u32,
}

/// One append-only chunk: text, one `u32` per line, and the runs of the lines that need them.
#[derive(Debug, Default)]
struct Chunk {
    /// Number of the chunk's first line in the block.
    first_line: u64,
    /// Text of all lines of the chunk, without separators.
    text: String,
    /// Per closed line: end offset in `text`, [`LINE_RICH`], [`LINE_CONTINUES`].
    lines: Vec<u32>,
    /// One entry per line with stored runs, in line order.
    rich: Vec<RichLine>,
    /// Runs of those lines, in order. While a line is open, its runs are at the end.
    runs: Vec<RunRec>,
}

impl Chunk {
    fn is_full(&self) -> bool {
        self.text.len() >= CHUNK_TARGET_BYTES || self.lines.len() >= CHUNK_MAX_LINES
    }

    /// Whether shrinking this chunk again and again would cost more than a small constant.
    /// A seal retires such a chunk instead: it is shrunk once and takes no further line.
    fn is_worth_retiring(&self) -> bool {
        self.text.len() >= SEAL_RETIRE_BYTES
            || self.lines.len() >= SEAL_RETIRE_ENTRIES
            || self.runs.len() >= SEAL_RETIRE_ENTRIES
    }

    fn memory(&self) -> HistoryMemory {
        HistoryMemory {
            text_bytes: self.text.capacity(),
            style_bytes: self.runs.capacity() * size_of::<RunRec>()
                + self.rich.capacity() * size_of::<RichLine>(),
            index_bytes: self.lines.capacity() * size_of::<u32>(),
        }
    }

    fn shrink(&mut self) {
        self.text.shrink_to_fit();
        self.lines.shrink_to_fit();
        self.rich.shrink_to_fit();
        self.runs.shrink_to_fit();
    }
}

/// The line that is still being appended to. Its text and runs are the tail of the last chunk.
#[derive(Debug, Clone, Copy)]
struct OpenLine {
    /// Start of its text in the chunk.
    start: u32,
    /// Start of its runs in the chunk's run list.
    runs_start: u32,
    /// Cells so far.
    cells: u32,
    /// It holds a double-width cluster.
    has_wide: bool,
}

/// A validated run of an appended row.
#[derive(Debug, Clone, Copy)]
struct Piece {
    start: usize,
    len: usize,
    clusters: u32,
    flags: u32,
    /// Index of the run in the row, for its style.
    run: usize,
}

/// Checks the runs of `row` against the contract of `console_terminal::StyleRun` and lists
/// them in `pieces`. Returns `false` if the row breaks the contract.
fn collect_pieces(row: &Row, pieces: &mut Vec<Piece>) -> bool {
    pieces.clear();
    let mut at = 0usize;
    for (index, run) in row.runs.iter().enumerate() {
        let start = run.start as usize;
        let len = run.len as usize;
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if start != at {
            return false;
        }
        let Some(text) = row.text.get(start..end) else {
            return false;
        };
        let cells = usize::from(run.cells);
        if len == 0 {
            if cells != 0 {
                return false;
            }
            continue;
        }
        let width = if run.wide { 2 } else { 1 };
        let chars = text.chars().count();
        let (clusters, flags) = if cells == chars * width {
            (chars, 0)
        } else if cells == width && len <= MAX_CLUSTER_BYTES {
            (1, META_CLUSTER)
        } else {
            return false;
        };
        pieces.push(Piece {
            start,
            len,
            // `chars <= len`, and `len` came from a `u32`.
            clusters: clusters as u32,
            flags: flags | if run.wide { META_WIDE } else { 0 },
            run: index,
        });
        at = end;
    }
    at == row.text.len()
}

/// Storage of the logical lines of one block.
#[derive(Debug)]
pub(super) struct Store {
    max_line_bytes: usize,
    chunks: Vec<Chunk>,
    open: Option<OpenLine>,
    closed_lines: u64,
    styles: StyleTable,
    /// Memory of all chunks but the last, which no longer changes.
    sealed: HistoryMemory,
    /// A seal shrank the last chunk and found it large: the next line starts a new chunk.
    retire_last: bool,
    scratch: Vec<Piece>,
}

impl Store {
    pub(super) fn new(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            chunks: Vec::new(),
            open: None,
            closed_lines: 0,
            styles: StyleTable::default(),
            sealed: HistoryMemory::default(),
            retire_last: false,
            scratch: Vec::new(),
        }
    }

    /// Number of lines that are closed. The open line, if any, has this number.
    pub(super) fn closed_lines(&self) -> u64 {
        self.closed_lines
    }

    /// Whether a line is open.
    pub(super) fn has_open_line(&self) -> bool {
        self.open.is_some()
    }

    /// The style table.
    pub(super) fn styles(&self) -> &StyleTable {
        &self.styles
    }

    /// Heap bytes held.
    pub(super) fn memory(&self) -> HistoryMemory {
        let mut memory = self.sealed;
        if let Some(chunk) = self.chunks.last() {
            memory.add(chunk.memory());
        }
        memory.style_bytes += self.styles.bytes();
        memory.index_bytes += self.chunks.capacity() * size_of::<Chunk>()
            + self.scratch.capacity() * size_of::<Piece>();
        memory
    }

    /// Gives back the spare capacity of the buffers that are still growing. O(their size).
    pub(super) fn compact(&mut self) {
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.shrink();
        }
        self.chunks.shrink_to_fit();
        self.styles.shrink();
        self.scratch = Vec::new();
    }

    /// Closes the open line, if any, as a line that ends here: its last row is not
    /// soft-wrapped, and the next appended row starts a new line. Then gives back spare
    /// capacity at amortised constant cost, because a program can make the engine seal
    /// after every row (a clear in a loop):
    ///
    /// - the last chunk is shrunk; if it is large, it is retired, so it is never shrunk or
    ///   grown again and its size was paid for by the rows appended to it;
    /// - a small style table is shrunk, a large one is left alone;
    /// - the scratch list is dropped.
    pub(super) fn seal(&mut self) {
        self.close_line(false);
        self.scratch = Vec::new();
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.shrink();
            self.retire_last = chunk.is_worth_retiring();
        }
        if self.styles.len() <= SEAL_SMALL_STYLES {
            self.styles.shrink();
        }
    }

    /// A view of the open line.
    pub(super) fn open_line(&self) -> Option<LineRef<'_>> {
        let open = self.open?;
        let chunk = self.chunks.last()?;
        Some(LineRef {
            // `start` was the length of the text when the line was opened.
            text: &chunk.text[open.start as usize..],
            runs: LineRuns::Stored(&chunk.runs[open.runs_start as usize..]),
            cells: open.cells,
            has_wide: open.has_wide,
            continues: true,
        })
    }

    /// A cursor at closed line `line`.
    pub(super) fn cursor(&self, line: u64) -> LineCursor<'_> {
        let chunk = self.chunks.partition_point(|chunk| chunk.first_line <= line).saturating_sub(1);
        let Some(found) = self.chunks.get(chunk) else {
            return LineCursor { store: self, chunk: 0, line: 0, rich: 0 };
        };
        // A chunk holds at most `CHUNK_MAX_LINES` lines; a line past the end is clamped.
        let local = usize::try_from(line.saturating_sub(found.first_line))
            .unwrap_or(usize::MAX)
            .min(found.lines.len());
        let rich = found.rich.partition_point(|entry| (entry.line as usize) < local);
        LineCursor { store: self, chunk, line: local, rich }
    }

    /// Appends one row: its cells join the open line, and the line is closed unless the row
    /// is soft-wrapped.
    pub(super) fn append_row(&mut self, row: &Row, ops: &mut HistoryOps) {
        ops.rows_appended += 1;
        let mut pieces = std::mem::take(&mut self.scratch);
        let valid = collect_pieces(row, &mut pieces);
        if self.open.is_none() {
            self.begin_line();
        }
        if valid {
            for piece in &pieces {
                let style = self.styles.intern(row.runs[piece.run].style);
                let meta = (style << META_STYLE_SHIFT) | piece.flags;
                let text = &row.text[piece.start..piece.start + piece.len];
                self.push_split(text, piece.clusters, meta, ops);
            }
        } else {
            // The row breaks the run contract: keep the text, one unstyled cell per `char`.
            ops.rows_repaired += 1;
            let mut rest = row.text.as_str();
            while !rest.is_empty() {
                let mut cut = rest.len().min(REPAIR_PIECE);
                // At most three steps back: `REPAIR_PIECE` is larger than a `char`.
                while !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                let (head, tail) = rest.split_at(cut);
                self.push_split(head, head.chars().count() as u32, 0, ops);
                rest = tail;
            }
        }
        if pieces.capacity() <= SCRATCH_KEEP {
            pieces.clear();
            self.scratch = pieces;
        }
        if !row.wrapped {
            self.close_line(false);
        }
    }

    /// Bytes of the open line.
    fn open_len(&self) -> usize {
        match (self.open, self.chunks.last()) {
            (Some(open), Some(chunk)) => chunk.text.len() - open.start as usize,
            _ => 0,
        }
    }

    /// Opens a line at the end of the last chunk, or in a new chunk if that one is full.
    fn begin_line(&mut self) {
        if self.retire_last || self.chunks.last().is_none_or(Chunk::is_full) {
            self.retire_last = false;
            if let Some(chunk) = self.chunks.last_mut() {
                chunk.shrink();
                self.sealed.add(chunk.memory());
            }
            if self.chunks.is_empty() {
                // Most blocks fit one chunk: no spare chunk headers for them.
                self.chunks.reserve_exact(1);
            }
            self.chunks.push(Chunk { first_line: self.closed_lines, ..Chunk::default() });
        }
        if let Some(chunk) = self.chunks.last() {
            // A chunk holds less than `CHUNK_TARGET_BYTES` plus one line of at most
            // `MAX_LINE_BYTES` when a line is opened in it, so offsets fit 30 bits; it holds
            // at most one run per byte.
            self.open = Some(OpenLine {
                start: chunk.text.len() as u32,
                runs_start: chunk.runs.len() as u32,
                cells: 0,
                has_wide: false,
            });
        }
    }

    /// Closes the open line. `continues` marks a cut at the line-length limit.
    fn close_line(&mut self, continues: bool) {
        let (Some(open), Some(chunk)) = (self.open.take(), self.chunks.last_mut()) else {
            return;
        };
        let mut entry = chunk.text.len() as u32;
        if continues {
            entry |= LINE_CONTINUES;
        }
        let runs_start = open.runs_start as usize;
        let plain = match &chunk.runs[runs_start..] {
            [] => true,
            [run] => run.meta == 0 && run.len == run.clusters,
            _ => false,
        };
        if plain {
            // Unstyled one-cell ASCII: the line index alone describes the line.
            chunk.runs.truncate(runs_start);
        } else {
            entry |= LINE_RICH;
            chunk.rich.push(RichLine {
                line: chunk.lines.len() as u32,
                runs_end: chunk.runs.len() as u32,
                cells: open.cells | if open.has_wide { RICH_WIDE } else { 0 },
            });
        }
        chunk.lines.push(entry);
        self.closed_lines += 1;
    }

    /// Adds `clusters` clusters with the text `text` to the open line.
    fn push_piece(&mut self, text: &str, clusters: u32, meta: u32, ops: &mut HistoryOps) {
        let (Some(open), Some(chunk)) = (self.open.as_mut(), self.chunks.last_mut()) else {
            return;
        };
        ops.pieces_appended += 1;
        chunk.text.push_str(text);
        // A piece is at most one line long.
        let len = text.len() as u32;
        match chunk.runs[open.runs_start as usize..].last_mut() {
            Some(last) if last.joins(meta) => {
                last.len += len;
                last.clusters += clusters;
            }
            _ => chunk.runs.push(RunRec { len, clusters, meta }),
        }
        open.cells += clusters * (1 + (meta & META_WIDE));
        open.has_wide |= meta & META_WIDE != 0;
    }

    /// Adds a run to the open line. Where the line would grow past the line-length limit, it
    /// is cut at a cluster boundary and the rest starts a new line.
    fn push_split(&mut self, mut text: &str, mut clusters: u32, meta: u32, ops: &mut HistoryOps) {
        loop {
            let used = self.open_len();
            let room = self.max_line_bytes.saturating_sub(used);
            if text.len() <= room {
                self.push_piece(text, clusters, meta, ops);
                return;
            }
            let mut cut = 0;
            if meta & META_CLUSTER == 0 {
                // One-`char` clusters: the longest prefix of whole `char`s that fits.
                cut = room;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
            }
            if cut == 0 {
                if used > 0 {
                    self.cut_line(ops);
                    continue;
                }
                // Not even one cluster fits an empty line: the line holds this cluster alone.
                if meta & META_CLUSTER != 0 {
                    self.push_piece(text, clusters, meta, ops);
                    return;
                }
                cut = text.chars().next().map_or(text.len(), char::len_utf8);
            }
            let (head, tail) = text.split_at(cut);
            let count = if text.len() == clusters as usize { cut } else { head.chars().count() };
            // Part of the run: at most `clusters`, which is a `u32`.
            let count = count as u32;
            self.push_piece(head, count, meta, ops);
            text = tail;
            clusters -= count;
            if text.is_empty() {
                return;
            }
            self.cut_line(ops);
        }
    }

    /// Closes the open line at the line-length limit and opens the next one.
    fn cut_line(&mut self, ops: &mut HistoryOps) {
        ops.forced_breaks += 1;
        self.close_line(true);
        self.begin_line();
    }
}

/// A cursor over the closed lines of a [`Store`], in order.
#[derive(Debug, Clone, Copy)]
pub(super) struct LineCursor<'a> {
    store: &'a Store,
    chunk: usize,
    /// Index of the line in the chunk.
    line: usize,
    /// Index of the first entry of the chunk's `rich` list at or after `line`.
    rich: usize,
}

impl<'a> LineCursor<'a> {
    /// The line at the cursor; `None` after the last closed line.
    pub(super) fn line(&self) -> Option<LineRef<'a>> {
        let chunk = self.store.chunks.get(self.chunk)?;
        let entry = *chunk.lines.get(self.line)?;
        let start = match self.line.checked_sub(1) {
            Some(previous) => chunk.lines[previous] & LINE_END,
            None => 0,
        };
        // Line ends are `char` boundaries: lines are cut between clusters only.
        let text = &chunk.text[start as usize..(entry & LINE_END) as usize];
        let continues = entry & LINE_CONTINUES != 0;
        if entry & LINE_RICH == 0 {
            return Some(LineRef::plain(text, continues));
        }
        // Every line with `LINE_RICH` has its entry, in line order.
        let rich = chunk.rich[self.rich];
        let runs_start = match self.rich.checked_sub(1) {
            Some(previous) => chunk.rich[previous].runs_end,
            None => 0,
        };
        Some(LineRef {
            text,
            runs: LineRuns::Stored(&chunk.runs[runs_start as usize..rich.runs_end as usize]),
            cells: rich.cells & !RICH_WIDE,
            has_wide: rich.cells & RICH_WIDE != 0,
            continues,
        })
    }

    /// Moves to the next closed line. Does nothing after the last one.
    pub(super) fn advance(&mut self) {
        let Some(chunk) = self.store.chunks.get(self.chunk) else {
            return;
        };
        let Some(entry) = chunk.lines.get(self.line) else {
            return;
        };
        if entry & LINE_RICH != 0 {
            self.rich += 1;
        }
        self.line += 1;
        if self.line >= chunk.lines.len() && self.chunk + 1 < self.store.chunks.len() {
            self.chunk += 1;
            self.line = 0;
            self.rich = 0;
        }
    }
}
