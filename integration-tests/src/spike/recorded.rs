//! Documents recorded by Spike A runs, read back from their text form ([`DocView::dump`]), so
//! that the judges of [`super::judge`] are tested on what real shells produced (WP M1-28).
//!
//! The parser reads what the recordings below need: blocks with their envelope, exit, and
//! rows. A dump with a command text, cut rows, or an alt screen is refused, not guessed at.

use console_blocks::{SegPhase, SegState};
use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};

use super::view::{BlockView, DocView, Labelled, RowView};

/// Reads a document from its dump. Block ids are new; parents, the cursor, and the order are
/// those of the dump.
pub fn parse(text: &str) -> Result<DocView, String> {
    let mut lines = text.lines().map(str::trim_end).filter(|line| !line.trim().is_empty());
    let head = lines.next().ok_or("an empty dump")?;
    let mut doc = header(head)?;
    let mut cursor = None;
    if let Some((_, at)) = head.split_once("; cursor #") {
        cursor = Some(at.parse::<usize>().map_err(|error| format!("cursor {at:?}: {error}"))?);
    }
    for line in lines {
        if let Some(row) = line.strip_prefix("     |") {
            let block = doc.blocks.last_mut().ok_or("a row before the first block")?;
            let (wrapped, text) = match row.chars().next() {
                Some('+') => (true, &row[1..]),
                Some(' ') => (false, &row[1..]),
                None => (false, ""),
                Some(other) => return Err(format!("row marker {other:?} in {line:?}")),
            };
            block.rows.push(RowView { text: text.to_owned(), wrapped });
        } else if line.starts_with('#') {
            let block = block(line, &doc.blocks)?;
            doc.blocks.push(block);
        } else {
            return Err(format!("not read: {line:?}"));
        }
    }
    if let Some(at) = cursor {
        doc.cursor_block = Some(doc.blocks.get(at).ok_or("the cursor names no block")?.id);
    }
    Ok(doc)
}

fn header(line: &str) -> Result<DocView, String> {
    let bad = || format!("header {line:?}");
    let rest = line.strip_prefix("segmentation: ").ok_or_else(bad)?;
    let parts: Vec<&str> = rest.split("; ").collect();
    let (Some(seg), Some(size), Some(revision)) = (parts.first(), parts.get(1), parts.get(2))
    else {
        return Err(bad());
    };
    let seg: Vec<&str> = seg.split(' ').collect();
    let (cols, rows) =
        size.strip_prefix("size ").and_then(|size| size.split_once('x')).ok_or_else(bad)?;
    let revision = revision.strip_prefix("revision ").ok_or_else(bad)?;
    if seg.len() != 5 || seg[1] != "depth" || seg[3] != "alt_screen" {
        return Err(bad());
    }
    let phase = match seg[0] {
        "NotIntegrated" => SegPhase::NotIntegrated,
        "PromptStart" => SegPhase::PromptStart,
        "Input" => SegPhase::Input,
        "Executing" => SegPhase::Executing,
        "Finished" => SegPhase::Finished,
        _ => return Err(bad()),
    };
    let number = |word: &str| word.parse::<u64>().map_err(|_| bad());
    Ok(DocView {
        blocks: Vec::new(),
        seg: SegState { phase, alt_screen: seg[4] == "true", depth: number(seg[2])? as usize },
        alt: None,
        alt_rows: None,
        size: (number(cols)? as u16, number(rows)? as u16),
        revision: number(revision)?,
        cursor_block: None,
        cwd: None,
        with_rows: true,
    })
}

fn block(line: &str, earlier: &[BlockView]) -> Result<BlockView, String> {
    let bad = |what: &str| format!("{what} in {line:?}");
    if line.contains(" text=") {
        return Err(bad("a command text (not needed by the recordings)"));
    }
    let words: Vec<&str> = line.split(' ').collect();
    if words.len() < 5 {
        return Err(bad("too few fields"));
    }
    let kind = BlockKind::ALL
        .into_iter()
        .find(|kind| format!("{kind:?}") == words[1])
        .ok_or_else(|| bad("the kind"))?;
    let lifecycle = match words[2] {
        "Active" => BlockLifecycle::Active,
        "Finished" => BlockLifecycle::Finished,
        "Interrupted" => BlockLifecycle::Interrupted,
        _ => return Err(bad("the lifecycle")),
    };
    let trust = label(words[3]).ok_or_else(|| bad("the trust"))?;
    let mut view = BlockView {
        id: BlockId::new(),
        kind,
        parent: None,
        trust,
        lifecycle,
        text: None,
        text_lossy: false,
        cwd: None,
        exit: None,
        output_bytes: 0,
        ends_without_newline: false,
        rows: Vec::new(),
    };
    for word in &words[4..] {
        if let Some(at) = word.strip_prefix("parent=#") {
            let at: usize = at.parse().map_err(|_| bad("the parent"))?;
            view.parent = Some(earlier.get(at).ok_or_else(|| bad("a later parent"))?.id);
        } else if let Some(bytes) = word.strip_prefix("bytes=") {
            view.output_bytes = bytes.parse().map_err(|_| bad("the byte count"))?;
        } else if *word == "ends_without_newline" {
            view.ends_without_newline = true;
        } else if let Some(exit) = word.strip_prefix("exit=") {
            let (value, tag) = exit.split_once('/').ok_or_else(|| bad("the exit"))?;
            let value = match value {
                "Unknown" => ExitInfo::Unknown,
                code => code
                    .strip_prefix("Code(")
                    .and_then(|code| code.strip_suffix(')'))
                    .and_then(|code| code.parse().ok())
                    .map(ExitInfo::Code)
                    .ok_or_else(|| bad("the exit code"))?,
            };
            let trust = label(tag).ok_or_else(|| bad("the exit's trust"))?;
            view.exit = Some(Labelled { value, trust });
        } else {
            return Err(bad(&format!("the field {word:?}")));
        }
    }
    Ok(view)
}

fn label(word: &str) -> Option<Trust> {
    match word {
        "Verified" => Some(Trust::Verified),
        "Unverified" => Some(Trust::Unverified),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Recordings: the documents of the four cmd rows of run `48f6f076` (pinned ConPTY, cmd
// 10.0.19041.4355; `docs/progress/spikes/spike-a.md` at commit 76e0c91, "Failed rows"),
// verbatim. That run's
// dump did not print the cursor; the tests say where they put it.
// ---------------------------------------------------------------------------------------

/// `pinned::cmd::d_redraw`: the echo of the typed line wraps over two rows.
pub const CMD_D_REDRAW: &str = r#"
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 335
#0 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-LHNJE3\work>
#1 Command Finished Unverified bytes=0 exit=Unknown/Unverified
#2 TerminalOutput Finished Unverified parent=#1 bytes=10328
     |
     |+                                                  echo start& echo.& (for /L %i in (1,1,50) do @"C:\Program Files\Git\us
     | r\bin\printf.exe" "\033[1A\r\033[Kstep %i of 50\n")& echo done
     | start
     | step 50 of 50
     | done
     |
#3 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-LHNJE3\work>
#4 Command Active Unverified bytes=0
#5 TerminalOutput Active Unverified parent=#4 bytes=0
     |
"#;

/// The line `d_redraw` typed into cmd in that run.
pub const CMD_D_REDRAW_LINE: &str = r#"echo start& echo.& (for /L %i in (1,1,50) do @"C:\Program Files\Git\usr\bin\printf.exe" "\033[1A\r\033[Kstep %i of 50\n")& echo done"#;

/// `pinned::cmd::f_background`: `bg-late` arrived while cmd waited for input, in the region
/// that cmd's input start had opened; then `echo after-bg` was typed into it.
pub const CMD_F_BACKGROUND: &str = r#"
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 48
#0 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-3gX3Qi\work>
#1 Command Finished Unverified bytes=0 exit=Unknown/Unverified
#2 TerminalOutput Finished Unverified parent=#1 bytes=249
     |
     |                                                   start /b cmd /d /c "ping -n 2 127.0.0.1 >nul & echo bg-lat^e"
     |
#3 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-3gX3Qi\work>
#4 Command Finished Unverified bytes=0 exit=Unknown/Unverified
#5 TerminalOutput Finished Unverified parent=#4 bytes=179
     | bg-late
     |
     |
     |
     | echo after-bg
     | after-bg
     |
#6 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-3gX3Qi\work>
#7 Command Active Unverified bytes=0
#8 TerminalOutput Active Unverified parent=#7 bytes=0
     |
"#;

/// `pinned::cmd::g_nested`: Windows PowerShell inside cmd, with open-channel prompt markers.
pub const CMD_G_NESTED: &str = r#"
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 97
#0 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-FsdGtF\work>
#1 Command Finished Unverified bytes=0 exit=Unknown/Unverified
#2 TerminalOutput Finished Unverified parent=#1 bytes=3292
     |
     |                                                   "C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo
     |+PS C:\Users\phili\AppData\Local\Temp\spa-FsdGtF\work> function prompt { "$([char]27)]133;D$([char]7)$([char]27)]133;A$([
     | char]7)inner> $([char]27)]133;B$([char]7)" }
#3 Prompt Finished Unverified parent=#1 bytes=722
     | inner>
     |
     |
     |
     |        echo inner-hi
     | inner-hi
#4 Prompt Finished Unverified parent=#1 bytes=248
     | inner>
     |
     |
     |
     |
     |
     |        exit
     |
#5 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-FsdGtF\work>
#6 Command Active Unverified bytes=0
#7 TerminalOutput Active Unverified parent=#6 bytes=0
     |
"#;

/// `pinned::cmd::g_nested_cmd`: cmd inside cmd, with open-channel prompt markers.
pub const CMD_G_NESTED_CMD: &str = r#"
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 51
#0 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-PEDH37\work>
#1 Command Finished Unverified bytes=0 exit=Unknown/Unverified
#2 TerminalOutput Finished Unverified parent=#1 bytes=721
     |
     |+                                                  "C:\WINDOWS\system32\cmd.exe" /d /k prompt $E]133;D$E\$E]133;A$E\inner
     | $G$E]133;B$E\$S
     |
#3 Prompt Finished Unverified parent=#1 bytes=345
     | inner>
     |
     |
     |
     |        echo inner-hi
     | inner-hi
     |
#4 Prompt Finished Unverified parent=#1 bytes=364
     | inner>
     |
     |
     |
     |
     |
     |
     |        exit
     |
#5 Prompt Finished Unverified bytes=50 ends_without_newline
     | C:\Users\phili\AppData\Local\Temp\spa-PEDH37\work>
#6 Command Active Unverified bytes=0
#7 TerminalOutput Active Unverified parent=#6 bytes=0
     |
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_reads_back_to_the_same_dump() {
        for recorded in [CMD_D_REDRAW, CMD_F_BACKGROUND, CMD_G_NESTED, CMD_G_NESTED_CMD] {
            let mut doc = parse(recorded).expect("a recording reads");
            let expected: Vec<&str> =
                recorded.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
            let dumped = doc.dump(usize::MAX);
            let got: Vec<&str> = dumped.lines().map(str::trim_end).collect();
            assert_eq!(got, expected);
            // With a cursor, the header says where it is, and it reads back.
            let last = doc.blocks.last().map(|block| block.id);
            doc.cursor_block = last;
            let again = parse(&doc.dump(usize::MAX)).expect("a dump with a cursor reads");
            assert_eq!(
                again.position(again.cursor_block.expect("a cursor")),
                Some(doc.blocks.len() - 1)
            );
        }
    }

    #[test]
    fn what_a_recording_cannot_say_is_refused() {
        let head = "segmentation: Input depth 1 alt_screen false; size 80x24; revision 1\n";
        for body in [
            "#0 Command Finished Verified bytes=0 text=\"ls\"/Verified\n",
            "#0 Prompt Finished Unverified bytes=1\n     (3 earlier rows not shown)\n",
            "#0 Prompt Finished Unverified parent=#1 bytes=1\n",
            "#0 Prompt Sleeping Unverified bytes=1\n",
        ] {
            assert!(parse(&format!("{head}{body}")).is_err(), "{body}");
        }
        assert!(parse("alt screen (3 rows):\n").is_err());
    }
}
