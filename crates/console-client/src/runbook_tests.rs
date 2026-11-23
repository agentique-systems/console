//! Runbook parsing and export (spec §3.7, §12.2, F-026): examples, the limits, and property-style
//! tests over random Markdown, nested fences, CRLF, and huge files (M3 plan addition 11).

use console_domain::env::ExecEnv;
use console_domain::kernel::KernelLevel;
use proptest::prelude::*;

use super::*;

fn launch(program: &str) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    }
}

fn profile(name: &str, program: &str) -> Profile {
    Profile { id: ProfileId::new(), name: name.to_owned(), launch: launch(program) }
}

fn md(text: &str) -> NewCell {
    NewCell::Markdown(text.to_owned())
}

fn cmd(text: &str) -> NewCell {
    NewCell::Command(text.to_owned())
}

/// Spec §18 Scenario I's file: headings, notes, and three `pwsh` blocks.
const SCENARIO_I: &str = "# Deploy\n\nThree steps.\n\n## Check\n\n```pwsh\nGet-Date\n```\n\n\
Then fail on purpose:\n\n```pwsh\nexit 3\n```\n\n```pwsh\nWrite-Output never\n```\n";

#[test]
fn headings_and_notes_become_markdown_and_blocks_commands() {
    let runbook = parse(SCENARIO_I).unwrap();
    assert_eq!(runbook.title().as_deref(), Some("Deploy"));
    assert_eq!(runbook.blocks(), 3);
    let imported = runbook.cells_for(&launch(r"C:\Program Files\PowerShell\7\pwsh.exe")).unwrap();
    assert_eq!(
        imported.cells,
        [
            md("# Deploy\n\nThree steps.\n\n## Check"),
            cmd("Get-Date"),
            md("Then fail on purpose:"),
            cmd("exit 3"),
            cmd("Write-Output never"),
        ]
    );
    assert_eq!(imported.commands(), 3);
    assert_eq!(imported.notice("PowerShell 7"), None);
}

#[test]
fn blocks_for_another_kernel_stay_notes_with_a_notice() {
    let text = "Intro\n\n```bash\nls -l\n```\n\n```pwsh\nGet-Item .\n```\n\n```json\n{}\n```\n";
    let imported = parse(text).unwrap().cells_for(&launch("pwsh")).unwrap();
    assert_eq!(
        imported.cells,
        [md("Intro\n\n```bash\nls -l\n```"), cmd("Get-Item ."), md("```json\n{}\n```")]
    );
    // A JSON block is no kernel's: no notice for it.
    assert_eq!(imported.other_kernels, BTreeMap::from([("bash".to_owned(), 1)]));
    assert_eq!(
        imported.notice("PowerShell 7").as_deref(),
        Some("1 block for bash was kept as notes: this notebook runs PowerShell 7.")
    );
    // For bash, the other way round.
    let imported = parse(text).unwrap().cells_for(&launch("/usr/bin/bash")).unwrap();
    assert_eq!(imported.commands(), 1);
    assert_eq!(imported.other_kernels, BTreeMap::from([("pwsh".to_owned(), 1)]));
}

#[test]
fn the_profile_that_runs_the_most_blocks_is_chosen() {
    let pwsh = profile("PowerShell 7", r"C:\Program Files\PowerShell\7\pwsh.exe");
    let windows = profile("Windows PowerShell", "powershell.exe");
    let bash = profile("Git Bash", r"C:\Program Files\Git\bin\bash.exe");
    let profiles = [bash.clone(), windows.clone(), pwsh.clone()];
    // Two pwsh blocks and one bash block: PowerShell 7 runs both (its own language).
    let text = "```pwsh\na\n```\n```bash\nb\n```\n```pwsh\nc\n```\n";
    let runbook = parse(text).unwrap();
    assert_eq!(runbook.choose(&profiles, Some(bash.id)).unwrap().id, pwsh.id);
    let ranked: Vec<&str> =
        runbook.rank(&profiles, Some(bash.id)).iter().map(|p| p.name.as_str()).collect();
    assert_eq!(ranked, ["PowerShell 7", "Windows PowerShell", "Git Bash"]);
    // `powershell` blocks: Windows PowerShell's own language, an alias of PowerShell 7.
    let runbook = parse("```powershell\na\n```\n").unwrap();
    assert_eq!(runbook.choose(&profiles, None).unwrap().id, windows.id);
    assert_eq!(runbook.matches(&pwsh.launch), Match { blocks: 1, exact: 0 });
    // `sh` runs in bash.
    let runbook = parse("```sh\nls\n```\n").unwrap();
    assert_eq!(runbook.choose(&profiles, Some(pwsh.id)).unwrap().id, bash.id);
    // Nothing matches: the default profile, else the first.
    let runbook = parse("# Notes only\n").unwrap();
    assert_eq!(runbook.choose(&profiles, Some(windows.id)).unwrap().id, windows.id);
    assert_eq!(runbook.choose(&profiles, None).unwrap().id, bash.id);
    assert!(runbook.choose(&[], None).is_none());
}

#[test]
fn a_kernel_language_is_its_program_name() {
    assert_eq!(kernel_language(&launch(r"C:\Program Files\PowerShell\7\pwsh.exe")), "pwsh");
    assert_eq!(kernel_language(&launch("/bin/bash")), "bash");
    assert_eq!(kernel_language(&launch("CMD.EXE")), "cmd");
    assert_eq!(kernel_language(&launch("/usr/bin/")), "shell");
}

#[test]
fn a_longer_fence_holds_shorter_ones() {
    let text = "````pwsh\n```\ninside\n```\n````\nafter\n";
    let imported = parse(text).unwrap().cells_for(&launch("pwsh")).unwrap();
    assert_eq!(imported.cells, [cmd("```\ninside\n```"), md("after")]);
    // A tilde fence is not closed by backticks, nor by fewer tildes.
    let text = "~~~~bash\n```\n~~~\n~~~~~\nafter\n";
    let imported = parse(text).unwrap().cells_for(&launch("bash")).unwrap();
    assert_eq!(imported.cells, [cmd("```\n~~~"), md("after")]);
    // A backtick fence whose info string holds a backtick is inline code, not a fence.
    let imported = parse("```pwsh `x`\nnot code\n").unwrap().cells_for(&launch("pwsh")).unwrap();
    assert_eq!(imported.cells, [md("```pwsh `x`\nnot code")]);
}

#[test]
fn crlf_a_byte_order_mark_and_an_unclosed_fence() {
    let text = "\u{feff}# T\r\n\r\n```pwsh\r\none\r\ntwo\r\n";
    let runbook = parse(text).unwrap();
    assert_eq!(runbook.title().as_deref(), Some("T"));
    // CommonMark: a fence that is never closed runs to the end of the file.
    let imported = runbook.cells_for(&launch("pwsh")).unwrap();
    assert_eq!(imported.cells, [md("# T"), cmd("one\ntwo")]);
}

#[test]
fn a_block_inside_a_list_item_loses_its_indentation() {
    let text = "1. Build:\n\n    ```bash\n    make\n      all\n    ```\n2. Done\n";
    let imported = parse(text).unwrap().cells_for(&launch("bash")).unwrap();
    assert_eq!(imported.cells, [md("1. Build:"), cmd("make\n  all"), md("2. Done")]);
}

#[test]
fn info_strings_give_the_language_in_lower_case() {
    for (info, language) in
        [("PWSH", "pwsh"), ("{.bash}", "bash"), ("pwsh title=x", "pwsh"), ("", ""), ("  ", "")]
    {
        let text = format!("```{info}\nx\n```\n");
        let runbook = parse(&text).unwrap();
        let found = match &runbook.blocks[0] {
            Block::Fence { source, .. } => runbook.language(*source).unwrap_or_default(),
            other => panic!("{other:?}"),
        };
        assert_eq!(found, language, "{info:?}");
    }
}

#[test]
fn an_export_with_output_imports_as_the_same_cells() {
    let cells = vec![
        ExportCell::Markdown("# Notes\n\nFirst".to_owned()),
        ExportCell::Markdown("Second".to_owned()),
        ExportCell::Command { text: "Get-Date".to_owned(), output: Some("Monday\n".to_owned()) },
        ExportCell::Command { text: "echo ```".to_owned(), output: Some("```\n".to_owned()) },
        ExportCell::Markdown("   ".to_owned()),
        ExportCell::Markdown("End".to_owned()),
    ];
    let text = export(&cells, "pwsh");
    assert_eq!(
        text,
        "# Notes\n\nFirst\n\n<!-- cell -->\n\nSecond\n\n```pwsh\nGet-Date\n```\n\n\
         <details><summary>Output</summary>\n\n```text\nMonday\n```\n\n</details>\n\n\
         ````pwsh\necho ```\n````\n\n<details><summary>Output</summary>\n\n````text\n```\n````\n\n\
         </details>\n\nEnd\n"
    );
    let imported = parse(&text).unwrap().cells_for(&launch("pwsh")).unwrap();
    assert_eq!(
        imported.cells,
        [md("# Notes\n\nFirst"), md("Second"), cmd("Get-Date"), cmd("echo ```"), md("End")]
    );
    // An output block that follows no command of this kernel is part of the notes.
    let imported = parse(&text).unwrap().cells_for(&launch("bash")).unwrap();
    assert_eq!(imported.commands(), 0);
    assert!(
        imported
            .cells
            .iter()
            .any(|cell| matches!(cell, NewCell::Markdown(s) if s.contains(OUTPUT_OPEN)))
    );
}

#[test]
fn the_limits_hold() {
    assert_eq!(parse(&"x".repeat(MAX_RUNBOOK_BYTES + 1)), Err(RunbookError::TooLarge));
    assert_eq!(parse_bytes(&[0xff, 0xfe]), Err(RunbookError::NotText));
    assert_eq!(parse("a\0b"), Err(RunbookError::Nul));
    let big = format!("```pwsh\n{}\n```\n", "x".repeat(MAX_CELL_TEXT_BYTES + 1));
    assert_eq!(parse(&big).unwrap().cells_for(&launch("pwsh")), Err(RunbookError::BlockTooLarge));
    let many = "```pwsh\nx\n```\n".repeat(MAX_RUNBOOK_CELLS + 1);
    assert_eq!(parse(&many).unwrap().cells_for(&launch("pwsh")), Err(RunbookError::TooManyCells));
    let enough = "```pwsh\nx\n```\n".repeat(MAX_RUNBOOK_CELLS);
    assert_eq!(
        parse(&enough).unwrap().cells_for(&launch("pwsh")).unwrap().commands(),
        MAX_RUNBOOK_CELLS
    );
}

/// A file of prose at the size limit, and one line longer than a cell: prose is split at line
/// ends (a too long line at a character boundary) into cells a request takes.
/// A file of blank lines is one block and no cell: the parser keeps offsets, not lines, so a
/// file of many lines or many small blocks stays a small multiple of its size in memory.
#[test]
fn a_file_of_blank_lines_is_one_block_and_no_cell() {
    let runbook = parse(&"\n".repeat(MAX_RUNBOOK_BYTES)).unwrap();
    assert_eq!(runbook.blocks.len(), 1);
    assert!(runbook.cells_for(&launch("bash")).unwrap().cells.is_empty());
    assert!(std::mem::size_of::<Block>() <= 32, "{}", std::mem::size_of::<Block>());
    let fences = parse(&"```\n```\n".repeat(MAX_RUNBOOK_BYTES / 8)).unwrap();
    assert_eq!(fences.blocks(), MAX_RUNBOOK_BYTES / 8);
}

#[test]
fn a_huge_file_of_prose_is_split_into_cells() {
    let line = "é".repeat(50);
    let mut text = String::new();
    while text.len() + line.len() < MAX_RUNBOOK_BYTES {
        text.push_str(&line);
        text.push('\n');
    }
    let imported = parse(&text).unwrap().cells_for(&launch("pwsh")).unwrap();
    assert!(
        imported.cells.len() > MAX_RUNBOOK_BYTES / MAX_CELL_TEXT_BYTES,
        "{}",
        imported.cells.len()
    );
    let mut joined = String::new();
    for cell in &imported.cells {
        let NewCell::Markdown(source) = cell else { panic!("only notes") };
        assert!(source.len() <= MAX_CELL_TEXT_BYTES);
        joined.push_str(source);
        joined.push('\n');
    }
    assert_eq!(joined, text, "nothing lost, nothing added");
    let long = "ä".repeat(MAX_CELL_TEXT_BYTES);
    let imported = parse(&long).unwrap().cells_for(&launch("pwsh")).unwrap();
    assert_eq!(imported.cells.len(), 2);
    let pieces: String = imported
        .cells
        .iter()
        .map(|cell| match cell {
            NewCell::Markdown(source) => {
                assert!(source.len() <= MAX_CELL_TEXT_BYTES);
                source.as_str()
            }
            NewCell::Command(_) => panic!("only notes"),
        })
        .collect();
    assert_eq!(pieces, long);
}

/// A Markdown cell as an import gives it back: without leading and trailing blank lines.
fn normalized(source: &str) -> String {
    let lines: Vec<&str> = source.split('\n').collect();
    let first = lines.iter().position(|line| !line.trim().is_empty()).unwrap_or(lines.len());
    let last = lines.iter().rposition(|line| !line.trim().is_empty()).map_or(0, |at| at + 1);
    if first >= last { String::new() } else { lines[first..last].join("\n") }
}

/// A line of notes: prose, headings, lists, quotes, tables, indented code; never a fence, a
/// cell break, or an output block's first line.
fn note_line() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 ,.!?*_()\\-]{0,40}",
        "#{1,6} [a-zA-Z ]{1,20}",
        "- [a-z ]{1,20}",
        "> [a-z ]{0,20}",
        "\\| [a-z]{1,5} \\| [0-9]{1,3} \\|",
        "    [a-z][a-z ]{0,20}",
        Just(String::new()),
    ]
}

fn note() -> impl Strategy<Value = String> {
    prop::collection::vec(note_line(), 1..6)
        .prop_map(|lines| lines.join("\n"))
        .prop_filter("not blank", |text| !text.trim().is_empty())
}

/// A command's text: anything but NUL and CR, with fences, cell breaks, and output blocks'
/// lines among its lines.
fn command_text() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        Just("```".to_owned()),
        Just("````pwsh".to_owned()),
        Just("  ~~~".to_owned()),
        Just(CELL_BREAK.to_owned()),
        Just(OUTPUT_OPEN.to_owned()),
        Just(OUTPUT_CLOSE.to_owned()),
        Just(String::new()),
        "[ -~]{0,30}",
        "[^\\x00\\r\\n]{0,10}",
    ];
    prop::collection::vec(line, 0..6).prop_map(|lines| lines.join("\n"))
}

fn export_cell() -> impl Strategy<Value = ExportCell> {
    prop_oneof![
        note().prop_map(ExportCell::Markdown),
        (command_text(), prop::option::of(command_text()))
            .prop_map(|(text, output)| ExportCell::Command { text, output }),
    ]
}

/// A piece of a runbook-like file: fences of every kind, line ends of both kinds, breaks,
/// output blocks' lines, and random text.
fn fragment() -> impl Strategy<Value = String> {
    let fences = prop_oneof![
        Just("```".to_owned()),
        Just("````pwsh".to_owned()),
        Just("```pwsh".to_owned()),
        Just("   ~~~bash".to_owned()),
        Just("~~~".to_owned()),
        Just("```` ".to_owned()),
    ];
    let rest = prop_oneof![
        Just("\n".to_owned()),
        Just("\r\n".to_owned()),
        Just(CELL_BREAK.to_owned()),
        Just(OUTPUT_OPEN.to_owned()),
        Just(OUTPUT_CLOSE.to_owned()),
        Just("# Title ##".to_owned()),
        "[^\\x00]{0,12}",
    ];
    prop_oneof![fences, rest]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Export and import again keep the cells (spec §3.7), outputs left out.
    #[test]
    fn an_export_imports_as_the_same_cells(cells in prop::collection::vec(export_cell(), 0..12)) {
        let text = export(&cells, "pwsh");
        let imported = parse(&text).unwrap().cells_for(&launch("pwsh")).unwrap();
        let expected: Vec<NewCell> = cells
            .iter()
            .map(|cell| match cell {
                ExportCell::Markdown(source) => NewCell::Markdown(normalized(source)),
                ExportCell::Command { text, .. } => NewCell::Command(text.clone()),
            })
            .collect();
        prop_assert_eq!(imported.cells, expected);
        prop_assert!(imported.other_kernels.is_empty());
        // And once more: an export of the import is the same file, without the outputs.
        let again: Vec<ExportCell> = cells
            .iter()
            .map(|cell| match cell {
                ExportCell::Markdown(source) => ExportCell::Markdown(normalized(source)),
                ExportCell::Command { text, .. } => {
                    ExportCell::Command { text: text.clone(), output: None }
                }
            })
            .collect();
        let reimported = parse(&export(&again, "pwsh")).unwrap().cells_for(&launch("pwsh")).unwrap();
        prop_assert_eq!(reimported, parse(&text).unwrap().cells_for(&launch("pwsh")).unwrap());
    }

    /// Any text: no panic, and an import within the limits: no blank note, no command more
    /// than there are blocks, every cell within a cell's size.
    #[test]
    fn any_text_parses_within_the_limits(pieces in prop::collection::vec(fragment(), 0..80)) {
        let text: String = pieces.concat();
        let runbook = parse(&text).unwrap();
        let _ = runbook.title();
        for program in ["pwsh", "bash", "cmd"] {
            let imported = runbook.cells_for(&launch(program)).unwrap();
            prop_assert!(imported.commands() <= runbook.blocks());
            prop_assert!(imported.cells.len() <= MAX_RUNBOOK_CELLS);
            for cell in &imported.cells {
                match cell {
                    NewCell::Markdown(source) => {
                        prop_assert!(!source.trim().is_empty());
                        prop_assert!(source.len() <= MAX_CELL_TEXT_BYTES);
                    }
                    NewCell::Command(text) => prop_assert!(text.len() <= MAX_CELL_TEXT_BYTES),
                }
                let (NewCell::Markdown(text) | NewCell::Command(text)) = cell;
                prop_assert!(!text.contains('\0'));
            }
        }
    }

    /// CRLF line ends import as the same cells as LF.
    #[test]
    fn crlf_is_lf(cells in prop::collection::vec(export_cell(), 0..8)) {
        let text = export(&cells, "pwsh");
        let crlf = text.replace('\n', "\r\n");
        prop_assert_eq!(
            parse(&crlf).unwrap().cells_for(&launch("pwsh")).unwrap(),
            parse(&text).unwrap().cells_for(&launch("pwsh")).unwrap()
        );
    }
}
