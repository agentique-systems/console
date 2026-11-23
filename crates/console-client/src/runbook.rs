//! Runbooks: a notebook as a portable Markdown file (spec §3.7, §12.2 "Runbooks", F-026), shared
//! by the GUI and the CLI (M3 plan decision 9).
//!
//! * **Parse** ([`parse`]): prose, headings included, becomes Markdown cells; fenced code blocks
//!   for the chosen kernel become command cells, which the daemon imports without runs (client
//!   protocol 2.3 `import_runbook`). Nothing here runs anything.
//! * **One kernel per surface** ([`Runbook::choose`]): the profile whose kernel matches the most
//!   fenced blocks, or the user's choice. Blocks for another kernel stay in the Markdown, and the
//!   import says how many ([`Imported::other_kernels`]), so the caller can tell the user.
//! * **Export** ([`export`]): Markdown cells as written; command cells as fenced blocks tagged
//!   with the kernel (` ```pwsh `); optionally each command's latest output as a collapsed block,
//!   which an import leaves out again. A runbook reads well in any Markdown viewer.
//!
//! # The format
//!
//! Fenced blocks follow CommonMark: three or more backticks or tildes, at any indentation (a
//! block inside a list item), closed by a line of at least as many of the same character; a
//! block that is never closed runs to the end of the file. The block's language is the first
//! word of its info string, in lower case. Two Markdown cells that follow each other are kept
//! apart by the line `<!-- cell -->`, which Markdown viewers do not show. So an export imports
//! again as the same cells, with two exceptions a person can see in the file: a Markdown cell
//! that holds a fenced block for the runbook's own kernel comes back as a command cell, and a
//! Markdown cell's leading and trailing blank lines are not kept.
//!
//! # Limits (untrusted input, spec §12.2)
//!
//! A runbook is at most [`MAX_RUNBOOK_BYTES`] and imports as at most
//! [`MAX_RUNBOOK_CELLS`] cells; a command block is at most [`MAX_CELL_TEXT_BYTES`] (prose is
//! split into cells of at most that size, at line ends). The parser makes one pass over the
//! lines and never recurses.

use std::collections::BTreeMap;

use console_domain::document::NewCell;
use console_domain::ids::ProfileId;
use console_domain::kernel::{LaunchSpec, Profile};
use console_domain::limits::{MAX_CELL_TEXT_BYTES, MAX_RUNBOOK_CELLS};

/// The largest runbook file read, in bytes *(tunable)*. An import must also fit one request of
/// the client protocol (1 MiB); the output blocks an export adds are left out of it.
pub const MAX_RUNBOOK_BYTES: usize = 4 * 1024 * 1024;

/// The line that keeps two Markdown cells apart (see the module documentation).
pub const CELL_BREAK: &str = "<!-- cell -->";

/// The first line of a command's output block in an export.
pub const OUTPUT_OPEN: &str = "<details><summary>Output</summary>";

/// The last line of a command's output block in an export.
pub const OUTPUT_CLOSE: &str = "</details>";

/// The fenced-block languages that name a kernel Console knows (a shell). A block for one of
/// these that the chosen profile does not run is kept as Markdown, with a notice; a block of any
/// other language (`json`, `text`, none) is simply part of the Markdown.
pub const KERNEL_LANGUAGES: &[&str] = &[
    "bash",
    "bat",
    "batch",
    "cmd",
    "fish",
    "nu",
    "nushell",
    "powershell",
    "ps",
    "ps1",
    "pwsh",
    "sh",
    "shell",
    "zsh",
];

/// Why a file is no runbook Console imports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunbookError {
    /// Larger than [`MAX_RUNBOOK_BYTES`].
    #[error("the runbook is larger than {} MiB", MAX_RUNBOOK_BYTES / (1024 * 1024))]
    TooLarge,
    /// Not UTF-8 text.
    #[error("the runbook is not UTF-8 text")]
    NotText,
    /// It holds a NUL character, which no cell may hold.
    #[error("the runbook holds a NUL character")]
    Nul,
    /// A command block is larger than a cell holds.
    #[error("a command block is larger than a cell holds ({} KiB)", MAX_CELL_TEXT_BYTES / 1024)]
    BlockTooLarge,
    /// It would import as more than [`MAX_RUNBOOK_CELLS`] cells.
    #[error("the runbook has more than {MAX_RUNBOOK_CELLS} cells")]
    TooManyCells,
}

/// One part of a runbook, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Block {
    /// Lines of prose (headings, text, lists, HTML), as written.
    Prose(Vec<String>),
    /// [`CELL_BREAK`]: the Markdown cells on either side stay apart.
    Break,
    /// A fenced code block.
    Fence {
        /// The first word of its info string, in lower case; `None` without one.
        language: Option<String>,
        /// Its content: the lines between the fences, joined by `\n`.
        text: String,
        /// The block as written, fences included.
        source: Vec<String>,
    },
    /// An export's output block ([`OUTPUT_OPEN`] … [`OUTPUT_CLOSE`]) right after a fenced
    /// block, as written.
    Output(Vec<String>),
}

/// A parsed runbook (see [`parse`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runbook {
    blocks: Vec<Block>,
}

/// The cells a runbook imports as for one kernel (see [`Runbook::cells_for`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// The cells, in file order: command cells for the kernel's blocks, Markdown cells for the
    /// rest.
    pub cells: Vec<NewCell>,
    /// Blocks for other kernels that were kept as Markdown: each language with its count.
    pub other_kernels: BTreeMap<String, usize>,
}

impl Imported {
    /// How many command cells the import has.
    #[must_use]
    pub fn commands(&self) -> usize {
        self.cells.iter().filter(|cell| matches!(cell, NewCell::Command(_))).count()
    }

    /// The notice for the blocks of other kernels, if there are any: what the user is told
    /// (spec §3.7 "imported as Markdown with a notice").
    #[must_use]
    pub fn notice(&self, profile: &str) -> Option<String> {
        if self.other_kernels.is_empty() {
            return None;
        }
        let blocks: usize = self.other_kernels.values().sum();
        let languages: Vec<&str> = self.other_kernels.keys().map(String::as_str).collect();
        let (noun, verb) = if blocks == 1 { ("block", "was") } else { ("blocks", "were") };
        Some(format!(
            "{blocks} {noun} for {} {verb} kept as notes: this notebook runs {profile}.",
            languages.join(", ")
        ))
    }
}

/// An open fence: its character, length, and indentation.
#[derive(Debug, Clone, Copy)]
struct Fence {
    ch: u8,
    len: usize,
    indent: usize,
}

/// The fence a line opens, with its info string, if it opens one.
fn fence_open(line: &str) -> Option<(Fence, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|byte| *byte == ch).count();
    if len < 3 {
        return None;
    }
    let info = rest[len..].trim();
    // CommonMark: a backtick fence's info string has no backtick (that is inline code).
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((Fence { ch, len, indent }, info))
}

/// Whether `line` closes `fence`: only the fence's character, at least as many, and spaces.
fn closes(line: &str, fence: Fence) -> bool {
    let trimmed = line.trim_matches(|c| c == ' ' || c == '\t');
    trimmed.len() >= fence.len && trimmed.bytes().all(|byte| byte == fence.ch)
}

/// The language of an info string: its first word, without a leading `{` or `.`, in lower case.
fn language_of(info: &str) -> Option<String> {
    let word = info.split_whitespace().next()?;
    let word = word.trim_start_matches(['{', '.']);
    let language: String = word
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
        .collect::<String>()
        .to_ascii_lowercase();
    (!language.is_empty()).then_some(language)
}

/// `line` without up to `indent` leading spaces.
fn strip_indent(line: &str, indent: usize) -> &str {
    let spaces = line.len() - line.trim_start_matches(' ').len();
    &line[spaces.min(indent)..]
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// The end of the fenced block that opens at `lines[start]`: the index of its closing line,
/// and whether there is one (an unclosed block runs to the last line).
fn fence_end(lines: &[&str], start: usize, fence: Fence) -> (usize, bool) {
    for (offset, line) in lines[start + 1..].iter().enumerate() {
        if closes(line, fence) {
            return (start + 1 + offset, true);
        }
    }
    (lines.len() - 1, false)
}

/// The output block of an export that starts after line `after`, if one does: the index of
/// its last line ([`OUTPUT_CLOSE`]). Blank lines, [`OUTPUT_OPEN`], blank lines, one closed
/// fenced block, blank lines, [`OUTPUT_CLOSE`]; anything else is no output block.
fn output_end(lines: &[&str], after: usize) -> Option<usize> {
    let mut at = after + 1;
    let skip_blank = |mut at: usize| {
        while at < lines.len() && is_blank(lines[at]) {
            at += 1;
        }
        at
    };
    at = skip_blank(at);
    if lines.get(at)?.trim() != OUTPUT_OPEN {
        return None;
    }
    at = skip_blank(at + 1);
    let (fence, _) = fence_open(lines.get(at)?)?;
    let (end, closed) = fence_end(lines, at, fence);
    if !closed {
        return None;
    }
    at = skip_blank(end + 1);
    (lines.get(at)?.trim() == OUTPUT_CLOSE).then_some(at)
}

/// Parses a runbook file (see the module documentation). Only size and NUL are refused here;
/// the cell limits apply to an import ([`Runbook::cells_for`]).
///
/// # Errors
///
/// [`RunbookError::TooLarge`], [`RunbookError::NotText`], or [`RunbookError::Nul`].
pub fn parse_bytes(bytes: &[u8]) -> Result<Runbook, RunbookError> {
    if bytes.len() > MAX_RUNBOOK_BYTES {
        return Err(RunbookError::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| RunbookError::NotText)?;
    parse(text)
}

/// Parses a runbook's text (see [`parse_bytes`]). Line ends may be `\n` or `\r\n`; a leading
/// byte-order mark is ignored.
///
/// # Errors
///
/// [`RunbookError::TooLarge`] or [`RunbookError::Nul`].
pub fn parse(text: &str) -> Result<Runbook, RunbookError> {
    if text.len() > MAX_RUNBOOK_BYTES {
        return Err(RunbookError::TooLarge);
    }
    if text.contains('\0') {
        return Err(RunbookError::Nul);
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut blocks = Vec::new();
    let mut prose: Vec<String> = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.trim() == CELL_BREAK {
            if !prose.is_empty() {
                blocks.push(Block::Prose(std::mem::take(&mut prose)));
            }
            blocks.push(Block::Break);
            at += 1;
            continue;
        }
        let Some((fence, info)) = fence_open(line) else {
            prose.push(line.to_owned());
            at += 1;
            continue;
        };
        if !prose.is_empty() {
            blocks.push(Block::Prose(std::mem::take(&mut prose)));
        }
        let (end, closed) = fence_end(&lines, at, fence);
        let content_end = if closed { end } else { end + 1 };
        let content: Vec<&str> = lines[at + 1..content_end]
            .iter()
            .map(|line| strip_indent(line, fence.indent))
            .collect();
        blocks.push(Block::Fence {
            language: language_of(info),
            text: content.join("\n"),
            source: lines[at..=end].iter().map(|line| (*line).to_owned()).collect(),
        });
        at = end + 1;
        if closed && let Some(output) = output_end(&lines, end) {
            blocks.push(Block::Output(
                lines[at..=output].iter().map(|line| (*line).to_owned()).collect(),
            ));
            at = output + 1;
        }
    }
    if !prose.is_empty() {
        blocks.push(Block::Prose(prose));
    }
    Ok(Runbook { blocks })
}

/// The heading of an ATX heading line (`# Title`), if the line is one.
fn heading(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let level = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &rest[level..];
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim_end();
    (!text.is_empty()).then_some(text)
}

/// A kernel's fenced-block language and the languages it also runs: the program's file name
/// (`pwsh`, `bash`, …) and its usual aliases.
fn languages(launch: &LaunchSpec) -> (String, &'static [&'static str]) {
    let tag = kernel_language(launch);
    let also: &'static [&'static str] = match tag.as_str() {
        "pwsh" => &["powershell", "ps1", "ps"],
        "powershell" => &["pwsh", "ps1", "ps"],
        "bash" | "zsh" => &["sh", "shell"],
        "sh" | "dash" | "ash" => &["shell"],
        "cmd" => &["bat", "batch"],
        "nu" => &["nushell"],
        _ => &[],
    };
    (tag, also)
}

/// The fenced-block language of a profile's kernel, as an export tags its command cells: the
/// program's file name without its extension, in lower case (`pwsh`, `bash`, `cmd`).
#[must_use]
pub fn kernel_language(launch: &LaunchSpec) -> String {
    let name = launch.program.rsplit(['/', '\\']).next().unwrap_or(&launch.program);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let tag: String =
        name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    if tag.is_empty() { "shell".to_owned() } else { tag }
}

/// How well a profile matches a runbook: the blocks in its own language, then those in an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Match {
    /// Blocks the profile runs (its language or an alias).
    pub blocks: usize,
    /// Of those, blocks in the profile's own language.
    pub exact: usize,
}

impl Runbook {
    /// The runbook's title: its first heading, without control characters and at most 200
    /// characters; `None` without a heading.
    #[must_use]
    pub fn title(&self) -> Option<String> {
        let first = self.blocks.iter().find_map(|block| match block {
            Block::Prose(lines) => lines.iter().find_map(|line| heading(line)),
            _ => None,
        })?;
        let title: String = first.chars().filter(|c| !c.is_control()).take(200).collect();
        let title = title.trim().to_owned();
        (!title.is_empty()).then_some(title)
    }

    /// How many fenced blocks the runbook has.
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.blocks.iter().filter(|block| matches!(block, Block::Fence { .. })).count()
    }

    /// How well `launch`'s kernel matches the runbook's fenced blocks.
    #[must_use]
    pub fn matches(&self, launch: &LaunchSpec) -> Match {
        let (tag, also) = languages(launch);
        let mut found = Match::default();
        for block in &self.blocks {
            if let Block::Fence { language: Some(language), .. } = block {
                if *language == tag {
                    found.blocks += 1;
                    found.exact += 1;
                } else if also.contains(&language.as_str()) {
                    found.blocks += 1;
                }
            }
        }
        found
    }

    /// The profiles in the order an open dialog offers them: the one that matches the most
    /// blocks first (then the most in its own language), then the default profile, then the
    /// daemon's order (M3 plan decision 9: one kernel per surface). The first is the choice
    /// when the user makes none.
    #[must_use]
    pub fn rank<'a>(
        &self,
        profiles: &'a [Profile],
        default: Option<ProfileId>,
    ) -> Vec<&'a Profile> {
        let mut ranked: Vec<(usize, &Profile)> = profiles.iter().enumerate().collect();
        ranked.sort_by_key(|(index, profile)| {
            let found = self.matches(&profile.launch);
            (
                std::cmp::Reverse(found.blocks),
                std::cmp::Reverse(found.exact),
                Some(profile.id) != default,
                *index,
            )
        });
        ranked.into_iter().map(|(_, profile)| profile).collect()
    }

    /// The profile a runbook opens with when the user chooses none: see [`Runbook::rank`].
    #[must_use]
    pub fn choose<'a>(
        &self,
        profiles: &'a [Profile],
        default: Option<ProfileId>,
    ) -> Option<&'a Profile> {
        self.rank(profiles, default).into_iter().next()
    }

    /// The cells the runbook imports as for `launch`'s kernel: command cells for its blocks,
    /// Markdown cells for everything else (prose split at [`CELL_BREAK`] and around command
    /// cells, without leading and trailing blank lines, and into cells of at most
    /// [`MAX_CELL_TEXT_BYTES`] at line ends). An export's output block after a command block is
    /// left out.
    ///
    /// # Errors
    ///
    /// [`RunbookError::BlockTooLarge`] or [`RunbookError::TooManyCells`].
    pub fn cells_for(&self, launch: &LaunchSpec) -> Result<Imported, RunbookError> {
        let (tag, also) = languages(launch);
        let runs = |language: &Option<String>| {
            language.as_deref().is_some_and(|l| l == tag || also.contains(&l))
        };
        let mut imported = Imported { cells: Vec::new(), other_kernels: BTreeMap::new() };
        let mut markdown: Vec<&str> = Vec::new();
        let mut after_command = false;
        for block in &self.blocks {
            match block {
                Block::Prose(lines) => {
                    markdown.extend(lines.iter().map(String::as_str));
                    after_command = false;
                }
                Block::Break => {
                    flush(&mut markdown, &mut imported.cells)?;
                    after_command = false;
                }
                Block::Fence { language, text, source } => {
                    if runs(language) {
                        flush(&mut markdown, &mut imported.cells)?;
                        if text.len() > MAX_CELL_TEXT_BYTES {
                            return Err(RunbookError::BlockTooLarge);
                        }
                        push(&mut imported.cells, NewCell::Command(text.clone()))?;
                        after_command = true;
                        continue;
                    }
                    if let Some(language) = language
                        && KERNEL_LANGUAGES.contains(&language.as_str())
                    {
                        *imported.other_kernels.entry(language.clone()).or_default() += 1;
                    }
                    markdown.extend(source.iter().map(String::as_str));
                    after_command = false;
                }
                Block::Output(lines) => {
                    if !after_command {
                        markdown.extend(lines.iter().map(String::as_str));
                    }
                    after_command = false;
                }
            }
        }
        flush(&mut markdown, &mut imported.cells)?;
        Ok(imported)
    }
}

/// Appends a cell, within [`MAX_RUNBOOK_CELLS`].
fn push(cells: &mut Vec<NewCell>, cell: NewCell) -> Result<(), RunbookError> {
    if cells.len() >= MAX_RUNBOOK_CELLS {
        return Err(RunbookError::TooManyCells);
    }
    cells.push(cell);
    Ok(())
}

/// Turns the prose collected so far into Markdown cells (none when it is blank).
fn flush(markdown: &mut Vec<&str>, cells: &mut Vec<NewCell>) -> Result<(), RunbookError> {
    let lines = std::mem::take(markdown);
    let first = lines.iter().position(|line| !is_blank(line));
    let last = lines.iter().rposition(|line| !is_blank(line));
    let (Some(first), Some(last)) = (first, last) else { return Ok(()) };
    let mut chunk = String::new();
    for line in &lines[first..=last] {
        // A line longer than a cell holds is cut at a character boundary.
        let mut line: &str = line;
        while line.len() > MAX_CELL_TEXT_BYTES {
            let mut cut = MAX_CELL_TEXT_BYTES;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            if !chunk.is_empty() {
                push(cells, NewCell::Markdown(std::mem::take(&mut chunk)))?;
            }
            push(cells, NewCell::Markdown(line[..cut].to_owned()))?;
            line = &line[cut..];
        }
        let needed = if chunk.is_empty() { line.len() } else { chunk.len() + 1 + line.len() };
        if needed > MAX_CELL_TEXT_BYTES {
            push(cells, NewCell::Markdown(std::mem::take(&mut chunk)))?;
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(line);
    }
    if !chunk.is_empty() {
        push(cells, NewCell::Markdown(chunk))?;
    }
    Ok(())
}

/// One cell of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportCell {
    /// A Markdown cell's source, written as it is.
    Markdown(String),
    /// A command cell: its text, and the latest run's output when the export includes it.
    Command {
        /// The command text.
        text: String,
        /// The output of its latest run, as plain text; `None` leaves it out.
        output: Option<String>,
    },
}

/// The fence for `text`: backticks, one more than the longest run of backticks in it, and at
/// least three, so that no line of the text closes it.
fn fence_for(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for byte in text.bytes() {
        run = if byte == b'`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    "`".repeat((longest + 1).max(3))
}

/// Writes `cells` as a runbook (spec §3.7): Markdown cells as written; command cells as fenced
/// blocks tagged `language` ([`kernel_language`]); with an output, the latest run's output as a
/// collapsed block after its command; [`CELL_BREAK`] between two Markdown cells. Blank Markdown
/// cells are left out.
#[must_use]
pub fn export(cells: &[ExportCell], language: &str) -> String {
    let mut out = String::new();
    let mut previous_markdown = false;
    for cell in cells {
        match cell {
            ExportCell::Markdown(source) => {
                let source = source.trim_end_matches(['\n', '\r']);
                if source.trim().is_empty() {
                    continue;
                }
                if previous_markdown {
                    out.push_str(CELL_BREAK);
                    out.push_str("\n\n");
                }
                out.push_str(source);
                out.push_str("\n\n");
                previous_markdown = true;
            }
            ExportCell::Command { text, output } => {
                let fence = fence_for(text);
                out.push_str(&format!("{fence}{language}\n{text}\n{fence}\n"));
                if let Some(output) = output {
                    let output = output.trim_end_matches('\n');
                    let fence = fence_for(output);
                    out.push_str(&format!(
                        "\n{OUTPUT_OPEN}\n\n{fence}text\n{output}\n{fence}\n\n{OUTPUT_CLOSE}\n"
                    ));
                }
                out.push('\n');
                previous_markdown = false;
            }
        }
    }
    let trimmed = out.trim_end_matches('\n').len();
    out.truncate(trimmed);
    out.push('\n');
    out
}

#[cfg(test)]
#[path = "runbook_tests.rs"]
mod tests;
