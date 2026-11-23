//! `console runbook open|export` (spec §3.7, F-026, §18 Scenario I).
//!
//! * **open** reads a Markdown file ([`console_client::runbook`]), imports it as a new notebook
//!   (`import_runbook`: its command cells are marked imported and have no runs; nothing runs and
//!   no kernel starts), and shows it in a new view of a workspace: in the running window, which
//!   shows a view another program made, or in a window it starts. Run in a kernel of Console, it
//!   starts no window: the one that shows that kernel's notebook shows the view. It starts the
//!   daemon when none runs. The kernel is the profile that matches the most fenced blocks, or
//!   `--profile`.
//! * **export** writes a notebook as a runbook: its Markdown cells as written, its command
//!   cells as fenced blocks tagged with the kernel, with `--output` each command's latest output
//!   as a collapsed block. It needs a running daemon.

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_client::runbook::{self, ExportCell, MAX_RUNBOOK_BYTES};
use console_client::{Client, ClientEvent, StreamMessage};
use console_domain::document::{CellKind, Document};
use console_domain::ids::{KernelSessionId, SurfaceId};
use console_domain::kernel::Profile;
use console_domain::limits::MAX_TITLE_CHARS;
use console_domain::output::OutputSource;
use console_domain::run::Run;
use console_domain::workspace::{LayoutNode, Pane, Surface, Workspace};
use console_protocol::client::SnapshotAssembler;

use super::{Failure, Global, USAGE, connect, connect_or_start, plain, plain_lines, window};

/// The most output `--output` writes per command *(tunable)*; longer output is cut at a line,
/// and the export says so.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Lines of output asked for at a time.
const OUTPUT_PAGE_LINES: u32 = 4096;

/// How long export waits for the notebook's document.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(20);

/// The workspace a runbook opens in when the daemon has none.
const NEW_WORKSPACE: &str = "Default";

/// A `console runbook` command.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum RunbookCommand {
    /// Open a Markdown file as a runbook: a new notebook with its notes and commands, in a new
    /// view. Nothing runs; "Run all" in the window runs its commands after you confirm them.
    Open(OpenArgs),
    /// Write a notebook as a runbook: its notes, and its commands as fenced code blocks.
    Export(ExportArgs),
}

/// The arguments of `console runbook open`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct OpenArgs {
    /// The Markdown file.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// The profile (its name or ID) whose kernel runs the commands; default: the one that
    /// matches the most code blocks.
    #[arg(long, value_name = "PROFILE")]
    pub profile: Option<String>,
    /// The workspace (its name or ID) of the new view; default: the first one.
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,
    /// Start no window: the notebook waits in its view for the next one.
    #[arg(long)]
    pub no_window: bool,
}

/// The arguments of `console runbook export`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ExportArgs {
    /// The notebook: its ID, or its title when no other notebook has it (`console ls`).
    #[arg(value_name = "NOTEBOOK")]
    pub notebook: String,
    /// The Markdown file to write, or `-` for standard output.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Add each command's latest output as a collapsed block.
    #[arg(long)]
    pub output: bool,
    /// Replace the file if it exists.
    #[arg(long)]
    pub force: bool,
}

/// Runs `command`.
///
/// # Errors
///
/// A [`Failure`] with its exit status.
pub fn run(global: &Global, command: &RunbookCommand) -> Result<(), Failure> {
    match command {
        RunbookCommand::Open(args) => open(global, args),
        RunbookCommand::Export(args) => export(global, args),
    }
}

/// Reads at most [`MAX_RUNBOOK_BYTES`] of `path` and parses it.
fn read(path: &Path) -> Result<runbook::Runbook, Failure> {
    let unreadable = |error: std::io::Error| Failure {
        code: USAGE,
        message: format!("cannot read {}: {error}", path.display()),
    };
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_RUNBOOK_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(unreadable)?;
    runbook::parse_bytes(&bytes)
        .map_err(|error| Failure::new(format!("{}: {error}", path.display())))
}

/// The title of the notebook a runbook opens as: its first heading, else the file's name.
fn title_of(runbook: &runbook::Runbook, path: &Path) -> String {
    let fallback = || {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().chars().filter(|c| !c.is_control()).collect())
            .filter(|stem: &String| !stem.trim().is_empty())
            .unwrap_or_else(|| "Runbook".to_owned())
    };
    let title = runbook.title().unwrap_or_else(fallback);
    title.chars().take(MAX_TITLE_CHARS).collect()
}

/// The profile named `wanted` (by ID, or by name without regard to case).
fn profile_named<'a>(profiles: &'a [Profile], wanted: &str) -> Option<&'a Profile> {
    profiles
        .iter()
        .find(|profile| profile.id.to_string() == wanted)
        .or_else(|| profiles.iter().find(|profile| profile.name.eq_ignore_ascii_case(wanted)))
}

/// The workspace named `wanted` (by ID, or by name), or the first one; one is created when the
/// daemon has none.
fn workspace_for(
    client: &Client,
    wanted: Option<&str>,
    global: &Global,
) -> Result<Workspace, Failure> {
    let failed = |error| Failure::client("runbook open", &error, &global.channel);
    let workspaces = client.list_workspaces().map_err(failed)?;
    match wanted {
        Some(wanted) => workspaces
            .into_iter()
            .find(|workspace| workspace.id.to_string() == wanted || workspace.name == wanted)
            .ok_or_else(|| Failure::new(format!("no workspace is called {}", plain(wanted, 60)))),
        None => match workspaces.into_iter().next() {
            Some(first) => Ok(first),
            None => client.create_workspace(NEW_WORKSPACE).map_err(failed),
        },
    }
}

fn open(global: &Global, args: &OpenArgs) -> Result<(), Failure> {
    let runbook = read(&args.file)?;
    let client = connect_or_start(global)?;
    let failed = |error| Failure::client("runbook open", &error, &global.channel);
    let (profiles, default) = client.list_profiles_and_default().map_err(failed)?;
    let profile = match &args.profile {
        Some(wanted) => profile_named(&profiles, wanted)
            .ok_or_else(|| Failure::new(format!("no profile is called {}", plain(wanted, 60))))?,
        None => runbook
            .choose(&profiles, default)
            .ok_or_else(|| Failure::new("the daemon lists no profile to open a runbook with"))?,
    };
    let imported = runbook
        .cells_for(&profile.launch)
        .map_err(|error| Failure::new(format!("{}: {error}", args.file.display())))?;
    let commands = imported.commands();
    let title = title_of(&runbook, &args.file);
    // Before the import: a workspace that is not there leaves no notebook behind.
    let workspace = workspace_for(&client, args.workspace.as_deref(), global)?;
    let surface =
        client.import_runbook(&title, profile.id, imported.cells.clone()).map_err(failed)?;
    let layout = LayoutNode::single(Pane::new(surface.id));
    let view = client.create_view(workspace.id, &title, Some(&layout)).map_err(failed)?;
    let in_a_kernel = in_a_kernel_of(&client);
    drop(client);
    println!(
        "Opened \u{201c}{}\u{201d} ({commands} command(s), none run) in a new view of \
         \u{201c}{}\u{201d}, with {}.",
        plain(&title, 80),
        plain(&workspace.name, 60),
        plain(&profile.name, 60)
    );
    println!("Notebook: {}", surface.id);
    if let Some(notice) = imported.notice(&plain(&profile.name, 60)) {
        eprintln!("console: {notice}");
    }
    if args.no_window {
        return Ok(());
    }
    if window::is_open(global) {
        println!("The running window shows it.");
        return Ok(());
    }
    // A kernel's environment may be anywhere (WSL, a container): no window is started from it.
    if in_a_kernel {
        println!("No window is open; the new view is in the sidebar of the next one.");
        return Ok(());
    }
    window::start(global, &window::WindowArgs::default(), Some(view.id))
        .map_err(|failure| Failure::new(format!("the runbook is open, but {}", failure.message)))
}

/// Whether this program runs in a live kernel session of the daemon `client` reaches (its
/// environment names the session, spec §6.7): then no window is started; an open one shows the
/// new view.
fn in_a_kernel_of(client: &Client) -> bool {
    let Some(id) = std::env::var(console_platform::procenv::KERNEL_SESSION_VARIABLE)
        .ok()
        .and_then(|value| value.parse::<KernelSessionId>().ok())
    else {
        return false;
    };
    client
        .list_kernel_sessions()
        .is_ok_and(|kernels| kernels.iter().any(|kernel| kernel.id == id && kernel.state.is_live()))
}

/// The notebook named `wanted`: by ID, or by a title no other notebook has.
fn notebook_named(surfaces: Vec<Surface>, wanted: &str) -> Result<Surface, Failure> {
    if let Ok(id) = wanted.parse::<SurfaceId>()
        && let Some(surface) = surfaces.iter().find(|surface| surface.id == id)
    {
        return Ok(surface.clone());
    }
    let mut titled: Vec<Surface> =
        surfaces.into_iter().filter(|surface| surface.title == wanted).collect();
    match titled.len() {
        0 => Err(Failure::new(format!("no notebook is called {}", plain(wanted, 60)))),
        1 => Ok(titled.remove(0)),
        count => Err(Failure::new(format!(
            "{count} notebooks are called {}; name one by its ID (console ls)",
            plain(wanted, 60)
        ))),
    }
}

/// The notebook's document, as the daemon has it now: a subscription's snapshot.
fn document_of(client: &Client, surface: &Surface) -> Result<Document, Failure> {
    let failed = |what: &str, why: String| Failure::new(format!("{what}: {why}"));
    let events = client.events();
    client
        .subscribe_document(surface.document, None)
        .map_err(|error| failed("the notebook's document", error.to_string()))?;
    let mut pages = SnapshotAssembler::new();
    let deadline = Instant::now() + SNAPSHOT_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::new("the daemon did not send the notebook's document"));
        }
        let event = events
            .recv_timeout(left)
            .map_err(|_| Failure::new("the daemon did not send the notebook's document"))?;
        let ClientEvent::Stream(body) = event else {
            return Err(Failure::new("the connection to the daemon ended"));
        };
        let Ok(StreamMessage::SnapshotPage(page)) = StreamMessage::decode(*body) else {
            continue;
        };
        if page.document != surface.document.to_bytes() {
            continue;
        }
        if let Some(snapshot) = pages
            .push(page)
            .map_err(|error| failed("the notebook's document", error.to_string()))?
        {
            return Document::from_snapshot(snapshot)
                .map_err(|error| failed("the notebook's document", error.to_string()));
        }
    }
}

/// A run's output as text, as a copy joins it: at most [`MAX_OUTPUT_BYTES`], cut at a line
/// with a last line that says so. Marker lines are not text.
fn output_of(client: &Client, run: &Run) -> Result<String, Failure> {
    let source = OutputSource::Run(run.id);
    let end = run.output.lines;
    let mut next = run.output.first_line;
    let mut text = String::new();
    let mut continues = false;
    while next < end {
        let want = u32::try_from(end - next).unwrap_or(u32::MAX).min(OUTPUT_PAGE_LINES);
        let page = client
            .fetch_output(source, next, want)
            .map_err(|error| Failure::new(format!("a command's output: {error}")))?;
        if page.lines.is_empty() || page.first_line != next {
            break;
        }
        for line in &page.lines {
            next += 1;
            if line.is_marker() {
                continue;
            }
            let piece = line.text.text();
            if text.len() + piece.len() + 1 > MAX_OUTPUT_BYTES {
                text.push_str(&format!("\n… ({} more line(s) not exported)", end - next + 1));
                return Ok(text);
            }
            if !text.is_empty() && !continues {
                text.push('\n');
            }
            text.push_str(piece);
            continues = line.continues;
        }
    }
    Ok(text)
}

fn export(global: &Global, args: &ExportArgs) -> Result<(), Failure> {
    let client = connect(global)?;
    let failed = |error| Failure::client("runbook export", &error, &global.channel);
    let surface = notebook_named(client.list_surfaces().map_err(failed)?, &args.notebook)?;
    let profiles = client.list_profiles().map_err(failed)?;
    let language = profiles
        .iter()
        .find(|profile| profile.id == surface.profile)
        .map_or_else(|| "shell".to_owned(), |profile| runbook::kernel_language(&profile.launch));
    let document = document_of(&client, &surface)?;
    let mut cells = Vec::new();
    for cell in document.cells() {
        match &cell.kind {
            CellKind::Markdown { source } => cells.push(ExportCell::Markdown(source.clone())),
            CellKind::Command(command) => {
                let output = match command.runs.last().and_then(|run| document.run(*run)) {
                    Some(run) if args.output => Some(output_of(&client, run)?),
                    _ => None,
                };
                cells.push(ExportCell::Command { text: command.text.clone(), output });
            }
            CellKind::Output(_) | CellKind::System(_) => {}
        }
    }
    drop(client);
    let text = runbook::export(&cells, &language);
    if args.file.as_os_str() == "-" {
        let mut stdout = std::io::stdout();
        // On a terminal, a control character in a command or its output would be carried out by
        // the terminal: it is shown as `?`. Into a pipe or a file the text goes as it is.
        let text = if stdout.is_terminal() { plain_lines(&text) } else { text };
        stdout
            .write_all(text.as_bytes())
            .map_err(|error| Failure::new(format!("cannot write the runbook: {error}")))?;
        return Ok(());
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if args.force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let written = options.open(&args.file).and_then(|mut file| file.write_all(text.as_bytes()));
    written.map_err(|error| {
        let hint = if error.kind() == std::io::ErrorKind::AlreadyExists {
            " (--force replaces it)"
        } else {
            ""
        };
        Failure::new(format!("cannot write {}: {error}{hint}", args.file.display()))
    })?;
    let commands = cells.iter().filter(|cell| matches!(cell, ExportCell::Command { .. })).count();
    println!(
        "Exported \u{201c}{}\u{201d} ({} cell(s), {commands} command(s)) to {}.",
        plain(&surface.title, 80),
        cells.len(),
        args.file.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use console_domain::ids::{DocumentId, ProfileId};

    use super::*;

    fn surface(title: &str) -> Surface {
        Surface {
            id: SurfaceId::new(),
            title: title.to_owned(),
            document: DocumentId::new(),
            profile: ProfileId::new(),
            kernel: None,
            revision: 1,
        }
    }

    #[test]
    fn a_notebook_is_named_by_its_id_or_a_title_of_its_own() {
        let (one, two, twin) = (surface("Deploy"), surface("Twin"), surface("Twin"));
        let all = vec![one.clone(), two.clone(), twin.clone()];
        assert_eq!(notebook_named(all.clone(), "Deploy").unwrap(), one);
        assert_eq!(notebook_named(all.clone(), &twin.id.to_string()).unwrap(), twin);
        assert!(notebook_named(all.clone(), "Twin").unwrap_err().message.contains("2 notebooks"));
        assert!(notebook_named(all, "None").is_err());
    }

    #[test]
    fn a_runbook_is_titled_by_its_heading_else_its_file() {
        let titled = runbook::parse("# Deploy\n").unwrap();
        assert_eq!(title_of(&titled, Path::new("x/steps.md")), "Deploy");
        let untitled = runbook::parse("text\n").unwrap();
        assert_eq!(title_of(&untitled, Path::new("x/steps.md")), "steps");
        assert_eq!(title_of(&untitled, Path::new("")), "Runbook");
    }

    #[test]
    fn a_file_too_large_or_missing_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let missing = read(&temp.path().join("none.md")).unwrap_err();
        assert_eq!(missing.code, USAGE);
        let big = temp.path().join("big.md");
        std::fs::write(&big, vec![b'x'; MAX_RUNBOOK_BYTES + 1]).unwrap();
        let refused = read(&big).unwrap_err();
        assert_eq!(refused.code, super::super::FAILURE);
        assert!(refused.message.contains("larger than"), "{}", refused.message);
    }
}
