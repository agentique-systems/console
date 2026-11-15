//! The judgements of the Spike A cases that depend on what the shell's integration reports
//! (spec §5.4 table; ADR-021 §2), as functions of a [`DocView`], so that each is tested on
//! recorded documents ([`super::recorded`]) as well as used by the live rows (WP M1-28).
//!
//! # The prompt-level shape (ADR-021 §2)
//!
//! A prompt-level shell (cmd) reports its prompt and its input start, and nothing else. Its
//! input start closes the prompt and opens the command block, so while it waits for input the
//! document ends in the prompt (finished), a command block (active), and that command's
//! output region (active), with the cursor in the region; the shell echoes what is typed into
//! that region. Output that arrives while it waits (a background job) lands there too, before
//! the echo. Pinned by `a_prompt_level_shell_waits_for_input_in_its_open_command_s_region` in
//! `console-blocks/tests/engine.rs`.

use console_domain::{BlockId, BlockKind};

use super::view::{BlockView, DocView};

/// What the session can report (spec §5.4 table; ADR-021 §2 for prompt level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Prompt, input, output, end, command line, exit code, all on the verified channel.
    Full,
    /// cmd: prompt boundaries and cwd, unverified; command blocks open at the input start.
    Prompt,
    /// No integration.
    Plain,
}

/// Whether `line` (trimmed) is the echo of one of the typed lines: cmd shows them in the
/// output region, after the prompt's column or after `More?` (ADR-021 consequences).
pub fn echo_of(line: &str, typed: &[&str]) -> bool {
    typed.iter().any(|typed| {
        let typed = typed.trim();
        !typed.is_empty() && (line == typed || line.ends_with(typed) || line.starts_with("More?"))
    })
}

/// One logical line of a region: its text, and its trimmed rows that are not blank.
struct Line {
    text: String,
    rows: Vec<String>,
}

/// The logical lines below `id`, in document order. Rows that continue on the next row
/// (soft wrap) are joined; such a row filled the screen's width, so the blanks that its
/// trimmed text lost at its end are put back (a column is a character here, which holds for
/// the ASCII lines the suite types).
fn lines(doc: &DocView, id: BlockId) -> Vec<Line> {
    let width = usize::from(doc.size.0);
    let mut lines = Vec::new();
    for block in doc.descendants(id) {
        let mut open: Option<Line> = None;
        for row in &block.rows {
            let line = open.get_or_insert_with(|| Line { text: String::new(), rows: Vec::new() });
            if row.wrapped {
                line.text.push_str(&format!("{:<width$}", row.text));
            } else {
                line.text.push_str(&row.text);
            }
            let text = row.text.trim();
            if !text.is_empty() {
                line.rows.push(text.to_owned());
            }
            if !row.wrapped {
                lines.extend(open.take());
            }
        }
        lines.extend(open);
    }
    lines
}

/// The trimmed, non-blank rows of a command's output. At prompt level the echo of the typed
/// lines is left out; it is recognised on logical lines, because the echo of a line longer
/// than the screen is wide wraps (`d_redraw` on cmd).
pub fn output(doc: &DocView, id: BlockId, typed: &[&str], level: Level) -> Vec<String> {
    lines(doc, id)
        .into_iter()
        .filter(|line| level != Level::Prompt || !echo_of(line.text.trim(), typed))
        .flat_map(|line| line.rows)
        .collect()
}

/// The judgement of `f_background` on the command typed after the background output arrived
/// (spec §5.5 item 5): its output starts with `first`.
///
/// At prompt level the command's region opened when the shell began to wait for input, so it
/// holds, in this order: exactly what arrived while the shell waited (`waited`: the region's
/// non-blank rows when the line was typed), the echo of `typed`, and the command's output,
/// which starts with `first`. Losing or moving what arrived while waiting fails, as does
/// output before the echo that was not there when the line was typed.
pub fn output_after_waiting(
    doc: &DocView,
    id: BlockId,
    typed: &str,
    waited: &[String],
    level: Level,
    first: &str,
) -> Result<(), String> {
    if level != Level::Prompt {
        let output = output(doc, id, &[typed], level);
        return match output.first() {
            Some(row) if row == first => Ok(()),
            _ => Err(format!("{typed}: output {output:?}")),
        };
    }
    let lines = lines(doc, id);
    let Some(echo) = lines.iter().position(|line| echo_of(line.text.trim(), &[typed])) else {
        return Err(format!("{typed}: its region has no echo of the typed line (ADR-021 §2)"));
    };
    let before: Vec<String> = lines[..echo].iter().flat_map(|line| line.rows.clone()).collect();
    let after: Vec<String> = lines[echo + 1..].iter().flat_map(|line| line.rows.clone()).collect();
    if before != waited {
        return Err(format!(
            "{typed}: its region holds {before:?} before the echo, but held {waited:?} when the \
             line was typed (ADR-021 §2: what arrives while the shell waits stays where it \
             arrived)"
        ));
    }
    match after.first() {
        Some(row) if row == first => Ok(()),
        _ => Err(format!("{typed}: output after the echo {after:?}, expected {first:?} first")),
    }
}

/// The non-blank rows below `id` (trimmed), in order: what [`output_after_waiting`] takes as
/// `waited`, read from the document as it was when the line was typed.
pub fn rows_below(doc: &DocView, id: BlockId) -> Vec<String> {
    lines(doc, id).into_iter().flat_map(|line| line.rows).collect()
}

/// Whether the document ends in the prompt-level shape of a shell that waits for input (see
/// the module documentation): `prompt` (finished), then `command` (active) whose only child is
/// its output region (active), which holds no text yet and has the cursor.
pub fn waits_in_open_region(
    doc: &DocView,
    prompt: &BlockView,
    command: &BlockView,
) -> Result<(), String> {
    if prompt.kind != BlockKind::Prompt || !prompt.is_closed() {
        return Err(format!("the prompt is a {:?} {:?} block", prompt.kind, prompt.lifecycle));
    }
    if command.kind != BlockKind::Command || command.is_closed() {
        return Err(format!(
            "after the prompt: a {:?} {:?} block, expected the command block its input start \
             opened, active",
            command.kind, command.lifecycle
        ));
    }
    let children: Vec<(BlockKind, bool)> =
        doc.children(command.id).iter().map(|block| (block.kind, block.is_closed())).collect();
    if children != [(BlockKind::TerminalOutput, false)] {
        return Err(format!(
            "the open command block's children (kind, closed): {children:?}; expected only its \
             active output region"
        ));
    }
    let Some(region) = doc.output_of(command.id) else {
        return Err("the open command block has no output region".to_owned());
    };
    let text = rows_below(doc, command.id);
    if !text.is_empty() {
        return Err(format!("the open command's region already holds {text:?}"));
    }
    if doc.cursor_block != Some(region.id) {
        let at = doc.cursor_block.and_then(|block| doc.position(block));
        return Err(format!(
            "the cursor is in block {at:?}, not in the open region #{:?}",
            doc.position(region.id)
        ));
    }
    Ok(())
}

/// The judgement of `g_nested` once the outer shell is back at its prompt: the top-level
/// blocks after the outer command `id`. With full integration only the next prompt; at
/// prompt level the prompt-level shape ([`waits_in_open_region`]). Anything more is a
/// boundary that the inner shell's markers forged (spec §5.4 rule 3).
pub fn after_outer_command(doc: &DocView, id: BlockId, level: Level) -> Result<(), String> {
    let top: Vec<&BlockView> = doc.top_level().collect();
    let at = top
        .iter()
        .position(|block| block.id == id)
        .ok_or("the outer command is not a top-level block")?;
    let after = &top[at + 1..];
    let kinds: Vec<BlockKind> = after.iter().map(|block| block.kind).collect();
    let expected: &[BlockKind] = match level {
        Level::Prompt => &[BlockKind::Prompt, BlockKind::Command],
        _ => &[BlockKind::Prompt],
    };
    if kinds != expected {
        return Err(format!(
            "top-level blocks after the outer command: {kinds:?}; expected {expected:?} (inner \
             markers forged outer boundaries?)"
        ));
    }
    match after {
        [prompt, command] => waits_in_open_region(doc, prompt, command),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use console_domain::BlockLifecycle;

    use super::*;
    use crate::spike::recorded::{self, parse};
    use crate::spike::view::RowView;

    /// The block at `index` in document order.
    fn at(doc: &DocView, index: usize) -> BlockId {
        doc.blocks[index].id
    }

    // ---- d_redraw ------------------------------------------------------------------------

    const D_EXPECTED: [&str; 3] = ["start", "step 50 of 50", "done"];

    #[test]
    fn d_redraw_accepts_cmd_s_wrapped_echo() {
        let doc = parse(recorded::CMD_D_REDRAW).expect("the recording");
        let got = output(&doc, at(&doc, 1), &[recorded::CMD_D_REDRAW_LINE], Level::Prompt);
        assert_eq!(got, D_EXPECTED);
    }

    #[test]
    fn d_redraw_rejects_an_echo_that_lost_its_wrap_and_a_leaked_step() {
        // A row that lost its soft-wrap flag is a broken logical line (§5.5 item 6): the two
        // halves of the echo are then output.
        let mut doc = parse(recorded::CMD_D_REDRAW).expect("the recording");
        doc.blocks[2].rows[1].wrapped = false;
        let got = output(&doc, at(&doc, 1), &[recorded::CMD_D_REDRAW_LINE], Level::Prompt);
        assert_ne!(got, D_EXPECTED);
        assert_eq!(got.len(), 5, "{got:?}");
        // A progress row that the redraw did not overwrite.
        let mut doc = parse(recorded::CMD_D_REDRAW).expect("the recording");
        doc.blocks[2].rows.insert(4, row("step 49 of 50"));
        let got = output(&doc, at(&doc, 1), &[recorded::CMD_D_REDRAW_LINE], Level::Prompt);
        assert_ne!(got, D_EXPECTED);
    }

    #[test]
    fn a_wrapped_echo_that_breaks_at_a_blank_is_still_the_echo() {
        // The blank at the end of a full row is trimmed from its text and put back.
        let mut doc = parse(recorded::CMD_D_REDRAW).expect("the recording");
        doc.size.0 = 10;
        doc.blocks[2].rows = vec![
            RowView { text: "echo abcd".to_owned(), wrapped: true },
            row("efg"),
            row("abcd efg"),
        ];
        assert_eq!(output(&doc, at(&doc, 1), &["echo abcd efg"], Level::Prompt), ["abcd efg"]);
        // With full integration the region holds no echo: nothing is left out.
        assert_eq!(output(&doc, at(&doc, 1), &["echo abcd efg"], Level::Full).len(), 3);
    }

    fn row(text: &str) -> RowView {
        RowView { text: text.to_owned(), wrapped: false }
    }

    // ---- f_background --------------------------------------------------------------------

    fn waited() -> Vec<String> {
        // The stream of that run: `bg-late` arrived right after cmd's input start, and the
        // case typed `echo after-bg` once it was there (`f_background` waits for it).
        vec!["bg-late".to_owned()]
    }

    #[test]
    fn f_background_accepts_output_that_arrived_while_cmd_waited() {
        let doc = parse(recorded::CMD_F_BACKGROUND).expect("the recording");
        let after = at(&doc, 4);
        let judged = output_after_waiting(
            &doc,
            after,
            "echo after-bg",
            &waited(),
            Level::Prompt,
            "after-bg",
        );
        assert_eq!(judged, Ok(()));
        // The judgement before WP M1-28 (the first output row) rejected this document.
        let old = output(&doc, after, &["echo after-bg"], Level::Prompt);
        assert_eq!(old.first().map(String::as_str), Some("bg-late"));
    }

    #[test]
    fn f_background_rejects_lost_moved_or_missing_output() {
        let doc = parse(recorded::CMD_F_BACKGROUND).expect("the recording");
        let after = at(&doc, 4);
        let judge = |doc: &DocView, waited: &[String]| {
            output_after_waiting(doc, after, "echo after-bg", waited, Level::Prompt, "after-bg")
        };
        // The background output is gone from the region (lost when the echo was drawn).
        let mut lost = doc.clone();
        lost.blocks[5].rows[0].text.clear();
        assert!(judge(&lost, &waited()).is_err());
        // Text before the echo that was not there when the line was typed: the earlier
        // command's echo leaking into the next region.
        let mut leaked = doc.clone();
        leaked.blocks[5].rows[1].text = doc.blocks[2].rows[1].text.clone();
        assert!(judge(&leaked, &waited()).is_err());
        // The command's own output is missing after its echo.
        let mut missing = doc.clone();
        missing.blocks[5].rows[5].text = "after-bf".to_owned();
        assert!(judge(&missing, &waited()).is_err());
        // No echo: the region is not the one the line was typed into.
        let mut no_echo = doc.clone();
        no_echo.blocks[5].rows[4].text.clear();
        assert!(judge(&no_echo, &waited()).is_err());
        // With full integration the first output row must be the command's own.
        assert!(
            output_after_waiting(&doc, after, "echo after-bg", &waited(), Level::Full, "after-bg")
                .is_err()
        );
    }

    // ---- g_nested, g_nested_cmd ----------------------------------------------------------

    /// A recording with the cursor in its last block, the open region: that run's dump did not
    /// print the cursor; the engine test `a_prompt_level_shell_waits_for_input_in_its_open_
    /// command_s_region` pins that cmd's input start puts it there.
    fn nested(recording: &str) -> DocView {
        let mut doc = parse(recording).expect("the recording");
        doc.cursor_block = doc.blocks.last().map(|block| block.id);
        doc
    }

    #[test]
    fn g_nested_accepts_cmd_s_next_prompt_and_open_command() {
        for recording in [recorded::CMD_G_NESTED, recorded::CMD_G_NESTED_CMD] {
            let doc = nested(recording);
            assert_eq!(after_outer_command(&doc, at(&doc, 1), Level::Prompt), Ok(()));
            // The judgement before WP M1-28 (only a prompt) rejected it.
            assert!(after_outer_command(&doc, at(&doc, 1), Level::Full).is_err());
        }
    }

    #[test]
    fn g_nested_rejects_forged_boundaries_and_a_wrong_wait() {
        for recording in [recorded::CMD_G_NESTED, recorded::CMD_G_NESTED_CMD] {
            let doc = nested(recording);
            let outer = at(&doc, 1);
            let judge = |doc: &DocView| after_outer_command(doc, outer, Level::Prompt);
            // The inner prompts at the top level: the inner markers forged outer boundaries.
            let mut forged = doc.clone();
            forged.blocks[3].parent = None;
            forged.blocks[4].parent = None;
            assert!(judge(&forged).is_err());
            // The cursor is not in the open region.
            let mut cursor = doc.clone();
            cursor.cursor_block = Some(at(&doc, 5));
            assert!(judge(&cursor).is_err());
            // The next prompt is still open.
            let mut open = doc.clone();
            open.blocks[5].lifecycle = BlockLifecycle::Active;
            assert!(judge(&open).is_err());
            // The command block after the prompt is already closed.
            let mut closed = doc.clone();
            closed.blocks[6].lifecycle = BlockLifecycle::Finished;
            assert!(judge(&closed).is_err());
            // Its region already holds text (inner output after the outer prompt).
            let mut text = doc.clone();
            text.blocks[7].rows[0].text = "inner-hi".to_owned();
            assert!(judge(&text).is_err());
            // An inner prompt inside the open command.
            let mut inner = doc.clone();
            let mut extra = doc.blocks[3].clone();
            extra.id = BlockId::new();
            extra.parent = Some(at(&doc, 6));
            inner.blocks.push(extra);
            assert!(judge(&inner).is_err());
        }
    }
}
