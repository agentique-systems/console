//! What a command header shows, as plain data (spec §4.6, §5.2, §5.4 rules 2 and 6, §7.5).
//!
//! [`CommandHeaderModel`] is what the caller knows about a command block; [`header_content`]
//! turns it into the exact strings the header element draws and announces. Everything a
//! reader sees or hears is decided here, without a window, so it can be tested as a table.

use console_domain::{
    BlockId, BlockLifecycle, CommandMeta, CommandStatus, ExecEnv, Timestamp, Trust,
};

use super::status::{
    StatusPresentation, format_duration, format_rows, format_running_time, spoken_duration,
    status_presentation,
};
use super::text::{
    DisplayCommand, MAX_LABEL_BYTES, bound_bytes, display_command, display_cwd, single_line,
};

/// Lines of command text a header shows before it counts the rest.
pub const HEADER_COMMAND_MAX_LINES: usize = 3;
/// Columns of a command line a header shows before it cuts the line.
pub const HEADER_COMMAND_MAX_COLS: usize = 200;
/// Columns of the working directory a header shows; a longer path keeps its end.
pub const HEADER_CWD_MAX_COLS: usize = 60;
/// Columns of an environment name (a WSL distribution) a header shows.
pub const HEADER_ENV_MAX_COLS: usize = 32;
/// What the accessible label of a header says about a command whose text was cut
/// ([`header_content_for`]): the reason why copying and rerunning it are not offered.
pub const COMMAND_CUT_LABEL: &str = "command text cut short";

/// Everything a command header shows; built by the caller from the document model
/// (spec §4.6).
///
/// The header never changes it and never fills a gap: a field that is `None` is shown as
/// nothing, or as "exit unknown" (spec §5.4 rule 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHeaderModel {
    /// The command block. Every [`BlockAction`] is emitted with it.
    pub block: BlockId,
    /// Command text, working directory, times and exit, as received.
    pub meta: CommandMeta,
    /// Lifecycle of the block; with `meta.exit` it decides the status.
    pub lifecycle: BlockLifecycle,
    /// Whether the metadata is verified. Unverified metadata is shown and labelled.
    pub trust: Trust,
    /// Where the command runs. Anything but the host is shown as a tag (spec §4.2).
    pub exec_env: ExecEnv,
    /// The current time, for the running time of an active block. The header reads no clock.
    pub now: Timestamp,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// Rows of output in the block; shown while it is collapsed.
    pub total_rows: u64,
}

/// What the user asked for on a block (spec §4.6 "Actions").
///
/// The chrome only **emits** these; it performs none of them. In particular
/// [`Rerun`](Self::Rerun) executes nothing: the caller types the command into the prompt and
/// the user decides (spec §4.6: "never auto-executes").
///
/// `CopyCommand` and `Rerun` work on the original [`CommandMeta::command`], not on the text
/// the header shows. The original is untrusted: it may contain line feeds, tabs and
/// bidirectional controls. For `Rerun` the caller must insert it into the prompt **without
/// submitting it**: a line feed in the text must not reach the shell as Enter (insert the
/// text as one bracketed paste, or do not offer to rerun text that has one), and the paste
/// rules of spec §13.2 apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockAction {
    /// Collapse the output, or expand it again.
    ToggleCollapse,
    /// Copy the command text: the original, not the shortened text the header shows.
    CopyCommand,
    /// Copy the output of the block.
    CopyOutput,
    /// Type the command into the prompt, without running it. The type's notes say what the
    /// caller must do with a command that has line feeds in it.
    Rerun,
    /// Bookmark the block, or remove its bookmark.
    Bookmark,
    /// Export the block.
    Export,
}

impl BlockAction {
    /// Every action, in the order the header offers them and the keyboard focus visits them.
    pub const ALL: [BlockAction; 6] = [
        BlockAction::ToggleCollapse,
        BlockAction::CopyCommand,
        BlockAction::CopyOutput,
        BlockAction::Rerun,
        BlockAction::Bookmark,
        BlockAction::Export,
    ];

    /// Stable identifier of the action; the last part of [`action_id`].
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::ToggleCollapse => "collapse",
            Self::CopyCommand => "copy-command",
            Self::CopyOutput => "copy-output",
            Self::Rerun => "rerun",
            Self::Bookmark => "bookmark",
            Self::Export => "export",
        }
    }

    /// The name of the action, as its button is announced. `collapsed` is the state of the
    /// block and matters only for [`ToggleCollapse`](Self::ToggleCollapse).
    #[must_use]
    pub fn label(self, collapsed: bool) -> &'static str {
        match self {
            Self::ToggleCollapse if collapsed => "Expand output",
            Self::ToggleCollapse => "Collapse output",
            Self::CopyCommand => "Copy command",
            Self::CopyOutput => "Copy output",
            Self::Rerun => "Rerun",
            Self::Bookmark => "Bookmark",
            Self::Export => "Export",
        }
    }
}

/// The parts of a command header that a test can find by [`part_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeaderPart {
    /// The command text.
    Command,
    /// Status icon and text.
    Status,
    /// The status icon alone: the glyph inside [`Status`](Self::Status).
    StatusIcon,
    /// The status text alone: the words inside [`Status`](Self::Status).
    StatusText,
    /// Duration, or running time.
    Duration,
    /// Working directory.
    Cwd,
    /// Execution-environment tag.
    EnvTag,
    /// The "unverified" badge.
    TrustBadge,
    /// The row count of a collapsed block.
    Rows,
}

/// The id of the header of `block`: its GPUI element id, its external accessibility id (UI
/// Automation `AutomationId`, spec §7.5) and its debug selector in headless tests.
#[must_use]
pub fn header_id(block: BlockId) -> String {
    format!("console.block.{block}.header")
}

/// The id of the button for `action` in the header of `block`; used like [`header_id`].
#[must_use]
pub fn action_id(block: BlockId, action: BlockAction) -> String {
    format!("console.block.{block}.action.{}", action.id())
}

/// The debug selector of one part of the header of `block`, for headless tests. Parts are
/// plain text inside the header and have no accessibility node of their own.
#[must_use]
pub fn part_id(block: BlockId, part: HeaderPart) -> String {
    let part = match part {
        HeaderPart::Command => "command",
        HeaderPart::Status => "status",
        HeaderPart::StatusIcon => "status.icon",
        HeaderPart::StatusText => "status.text",
        HeaderPart::Duration => "duration",
        HeaderPart::Cwd => "cwd",
        HeaderPart::EnvTag => "env",
        HeaderPart::TrustBadge => "trust",
        HeaderPart::Rows => "rows",
    };
    format!("console.block.{block}.header.{part}")
}

/// The clock of a running command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunningClock {
    /// Milliseconds since the command started when [`timed`](Self::timed), else the current
    /// time. Its whole seconds decide the step of the running mark, and its fraction when the
    /// next second begins.
    pub clock_ms: u64,
    /// Whether the start of the command is known, so that a running time is shown.
    pub timed: bool,
}

/// The exact content of a command header: every string it draws or announces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderContent {
    /// The command text to show; empty when no command text was received.
    pub command: DisplayCommand,
    /// Status icon, text and colour role.
    pub status: StatusPresentation,
    /// `Some` while the command runs.
    pub running: Option<RunningClock>,
    /// The duration of a closed command or the running time of an active one; `None` when
    /// the times needed for it were not received.
    pub duration: Option<String>,
    /// The working directory; `None` when none was received.
    pub cwd: Option<String>,
    /// The execution-environment tag, for example `WSL · Ubuntu`; `None` on the host.
    pub env_tag: Option<String>,
    /// Whether the "unverified" badge is shown.
    pub unverified: bool,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// The row count, shown while the output is collapsed.
    pub rows: Option<String>,
    /// The actions offered, in focus order. An action that needs the command text is not
    /// offered when there is none, or when it was cut ([`header_content_for`]).
    pub actions: Vec<BlockAction>,
    /// The accessible label of the header; see [`accessible_label`].
    pub label: String,
}

/// Decides what the header of `model` shows (spec §4.6, §5.4 rule 6).
///
/// * The status is [`CommandMeta::status`] shown by [`status_presentation`].
/// * A closed command shows [`CommandMeta::duration_ms`]; a running one shows `now` minus its
///   start, in whole seconds. If a time is missing, or the clock is behind the start, no
///   duration is shown.
/// * Command text and working directory are untrusted and go through
///   [`display_command`] and [`display_cwd`].
/// * `CopyCommand` and `Rerun` are offered only when command text was received.
///
/// The command text is taken to be the whole command. For text that was cut, use
/// [`header_content_for`].
#[must_use]
pub fn header_content(model: &CommandHeaderModel) -> HeaderContent {
    header_content_for(model, false)
}

/// [`header_content`] for a command whose text may have been cut (spec §4.6, §5.6 budgets).
///
/// `command_truncated` says that [`CommandMeta::command`] of `model` is not the whole command
/// that ran: whoever holds the block had to cut it (the document model keeps a bounded part of
/// a very long command). A cut command is another command, so the header then
///
/// * offers neither [`BlockAction::CopyCommand`] nor [`BlockAction::Rerun`], and
/// * says [`COMMAND_CUT_LABEL`] in its accessible label, among the things Console asserts
///   and before any text a program supplied.
///
/// What is left of the text is shown like any command text. Everything else is as in
/// [`header_content`].
///
/// The flag is a parameter and not a field of [`CommandHeaderModel`] only because a struct
/// literal of the model outside this module's work package cannot be changed with it (WP
/// M1-22 report, contract change request); it belongs in the model.
#[must_use]
pub fn header_content_for(model: &CommandHeaderModel, command_truncated: bool) -> HeaderContent {
    let meta = &model.meta;
    let status_kind = meta.status(model.lifecycle);
    let status = status_presentation(status_kind, meta.exit);

    let command = meta
        .command
        .as_deref()
        .map(|text| display_command(text, HEADER_COMMAND_MAX_LINES, HEADER_COMMAND_MAX_COLS))
        .unwrap_or_default();

    let running = (status_kind == CommandStatus::Running).then(|| {
        let elapsed = meta.started_at.and_then(|start| model.now.0.checked_sub(start.0));
        RunningClock { clock_ms: elapsed.unwrap_or(model.now.0), timed: elapsed.is_some() }
    });
    let (duration, duration_spoken) = match running {
        Some(RunningClock { clock_ms, timed: true }) => {
            (Some(format_running_time(clock_ms)), Some(spoken_duration(clock_ms, true)))
        }
        Some(_) => (None, None),
        None => match meta.duration_ms() {
            Some(ms) => (Some(format_duration(ms)), Some(spoken_duration(ms, false))),
            None => (None, None),
        },
    };

    let cwd = meta
        .cwd
        .as_ref()
        .map(|path| display_cwd(path, HEADER_CWD_MAX_COLS))
        .filter(|path| !path.is_empty());

    let env_name = match &model.exec_env {
        ExecEnv::Host => None,
        ExecEnv::Wsl { distro } => Some(single_line(distro, HEADER_ENV_MAX_COLS)),
    };
    let env_tag = env_name.as_ref().map(|name| format!("WSL · {name}"));

    let unverified = model.trust == Trust::Unverified;
    let rows = model.collapsed.then(|| format_rows(model.total_rows));

    let has_command = !command.is_empty();
    // What needs the command text needs all of it: text that was cut is not the command.
    let whole_command = has_command && !command_truncated;
    let actions = BlockAction::ALL
        .into_iter()
        .filter(|action| {
            whole_command || !matches!(action, BlockAction::CopyCommand | BlockAction::Rerun)
        })
        .collect();

    // The label says everything the header shows: the parts of a header are plain text
    // without accessibility nodes of their own, so nothing is announced twice (spec §7.5).
    //
    // What Console asserts comes first; what a program or a remote host supplied comes last,
    // named and quoted. Text in a command can then never be heard as the status, the exit
    // code or the trust of that command: the command `true, failed, exit code 1` is announced
    // as `succeeded, …, command: "true, failed, exit code 1"`.
    let mut label: Vec<String> = vec![status.spoken.clone()];
    label.extend(duration_spoken);
    label.extend(env_name.map(|name| format!("WSL {name}")));
    if unverified {
        label.push("unverified".to_owned());
    }
    if let Some(rows) = &rows {
        label.push(format!("output collapsed, {rows}"));
    }
    if has_command && command_truncated {
        label.push(COMMAND_CUT_LABEL.to_owned());
    }
    label.extend(cwd.as_ref().map(|cwd| format!("directory: \"{cwd}\"")));
    if has_command {
        let shown = command.lines.len();
        let which = match command.hidden_lines {
            0 => "command".to_owned(),
            _ if command.unread_rest => format!("command, first {shown} lines"),
            hidden => format!("command, first {shown} of {} lines", shown + hidden),
        };
        label.push(format!("{which}: \"{}\"", command.lines.join(" ⏎ ")));
    } else {
        label.push("command text unknown".to_owned());
    }
    // Every part is bounded already; the cut, if there is one, falls into the command text.
    let label = bound_bytes(label.join(", "), MAX_LABEL_BYTES);

    HeaderContent {
        command,
        status,
        running,
        duration,
        cwd,
        env_tag,
        unverified,
        collapsed: model.collapsed,
        rows,
        actions,
        label,
    }
}

/// The accessible label of a command header (spec §7.5: "label (command text, status, exit
/// code, duration)"), for example
/// `failed, exit code 101, 12 seconds, unverified, command: "cargo test"`.
///
/// In order: the status, with the exit code if one was reported; the duration in words; the
/// execution environment if it is not the host; `unverified` for unverified metadata; the row
/// count of collapsed output; then the working directory and, last, the command text as the
/// header shows it, or `command text unknown`.
///
/// The order is a defence (spec §13.2): what Console asserts is said before any text that a
/// program supplied, and that text is named and quoted, so a command cannot impersonate a
/// status. The visible header separates the two by layout: the command text has a row of its
/// own, and status, duration, tag and badge are separate elements in their own colours below
/// it. The label is at most [`MAX_LABEL_BYTES`] large.
#[must_use]
pub fn accessible_label(model: &CommandHeaderModel) -> String {
    header_content(model).label
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use console_domain::{EnvPath, ExitInfo};

    use super::super::status::{ColorRole, StatusIcon};
    use super::*;

    /// A finished, verified `cargo test` on the host that took 12 s and exited with 0.
    fn finished() -> CommandHeaderModel {
        CommandHeaderModel {
            block: BlockId::new(),
            meta: CommandMeta {
                command: Some("cargo test".to_owned()),
                cwd: None,
                started_at: Some(Timestamp(1_000_000)),
                ended_at: Some(Timestamp(1_012_000)),
                exit: Some(ExitInfo::Code(0)),
            },
            lifecycle: BlockLifecycle::Finished,
            trust: Trust::Verified,
            exec_env: ExecEnv::Host,
            now: Timestamp(2_000_000),
            collapsed: false,
            total_rows: 40,
        }
    }

    fn failed(code: i32) -> CommandHeaderModel {
        let mut model = finished();
        model.meta.exit = Some(ExitInfo::Code(code));
        model
    }

    /// The same command, still running, `elapsed_ms` after its start.
    fn running(elapsed_ms: u64) -> CommandHeaderModel {
        let mut model = finished();
        model.lifecycle = BlockLifecycle::Active;
        model.meta.ended_at = None;
        model.meta.exit = None;
        model.now = Timestamp(1_000_000 + elapsed_ms);
        model
    }

    // --- required test 4: accessible labels ---------------------------------------------------

    #[test]
    fn label_of_a_succeeded_command() {
        assert_eq!(accessible_label(&finished()), "succeeded, 12 seconds, command: \"cargo test\"");
    }

    #[test]
    fn label_of_a_failed_command_names_the_exit_code() {
        assert_eq!(
            accessible_label(&failed(101)),
            "failed, exit code 101, 12 seconds, command: \"cargo test\""
        );
    }

    #[test]
    fn label_of_a_running_command_has_its_running_time() {
        let label = |elapsed_ms| accessible_label(&running(elapsed_ms));
        assert_eq!(label(12_400), "running, 12 seconds, command: \"cargo test\"");
        assert_eq!(label(0), "running, 0 seconds, command: \"cargo test\"");
        assert_eq!(label(185_000), "running, 3 minutes 5 seconds, command: \"cargo test\"");
    }

    #[test]
    fn label_of_an_interrupted_command() {
        let mut model = finished();
        model.lifecycle = BlockLifecycle::Interrupted;
        model.meta.exit = None;
        model.meta.ended_at = None;
        assert_eq!(accessible_label(&model), "interrupted, command: \"cargo test\"");

        // A closing time, when the closing event supplied one, gives a duration.
        model.meta.ended_at = Some(Timestamp(1_000_800));
        assert_eq!(accessible_label(&model), "interrupted, 0.8 seconds, command: \"cargo test\"");
    }

    #[test]
    fn label_of_a_command_with_unknown_exit() {
        let mut model = finished();
        model.meta.exit = Some(ExitInfo::Unknown);
        assert_eq!(accessible_label(&model), "exit unknown, 12 seconds, command: \"cargo test\"");
        model.meta.exit = None;
        assert_eq!(accessible_label(&model), "exit unknown, 12 seconds, command: \"cargo test\"");
    }

    #[test]
    fn label_of_unverified_metadata_says_so() {
        let mut model = failed(101);
        model.trust = Trust::Unverified;
        assert_eq!(
            accessible_label(&model),
            "failed, exit code 101, 12 seconds, unverified, command: \"cargo test\""
        );
        model.trust = Trust::Verified;
        assert!(!accessible_label(&model).contains("unverified"));
    }

    #[test]
    fn label_of_a_wsl_command_names_the_environment_and_directory() {
        let mut model = finished();
        model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
        assert_eq!(
            accessible_label(&model),
            "succeeded, 12 seconds, WSL Ubuntu, command: \"cargo test\""
        );

        model.meta.cwd =
            Some(EnvPath::Wsl { distro: "Ubuntu".to_owned(), path: "/home/u/app".to_owned() });
        model.trust = Trust::Unverified;
        assert_eq!(
            accessible_label(&model),
            "succeeded, 12 seconds, WSL Ubuntu, unverified, directory: \"/home/u/app\", \
             command: \"cargo test\""
        );
    }

    #[test]
    fn label_without_command_text_does_not_invent_one() {
        // cmd.exe (ADR-021 §2): prompt boundaries only, no command text, exit unknown.
        let mut model = finished();
        model.meta.command = None;
        model.meta.exit = Some(ExitInfo::Unknown);
        assert_eq!(accessible_label(&model), "exit unknown, 12 seconds, command text unknown");

        model.meta = CommandMeta::default();
        assert_eq!(accessible_label(&model), "exit unknown, command text unknown");
    }

    #[test]
    fn label_of_collapsed_output_has_the_row_count() {
        let mut model = finished();
        model.collapsed = true;
        model.total_rows = 12_000;
        assert_eq!(
            accessible_label(&model),
            "succeeded, 12 seconds, output collapsed, 12,000 rows, command: \"cargo test\""
        );
    }

    #[test]
    fn label_shows_hidden_characters_and_says_what_is_cut() {
        let mut model = finished();
        model.meta.command = Some("echo a\u{202E}b\necho 2\necho 3\necho 4\necho 5".to_owned());
        assert_eq!(
            accessible_label(&model),
            "succeeded, 12 seconds, command, first 3 of 5 lines: \
             \"echo a⟨U+202E⟩b ⏎ echo 2 ⏎ echo 3\""
        );

        // A label is bounded however long the command is.
        model.meta.command = Some("x".repeat(4096));
        let label = accessible_label(&model);
        assert_eq!(label, format!("succeeded, 12 seconds, command: \"{}…\"", "x".repeat(199)));

        // A command that was not read to its end cannot say how many lines it has.
        model.meta.command = Some("line\n".repeat(100_000));
        assert_eq!(
            accessible_label(&model),
            "succeeded, 12 seconds, command, first 3 lines: \"line ⏎ line ⏎ line\""
        );
    }

    /// Follow-up 5 of the review: what Console asserts is said before any text that a program
    /// supplied, so that text cannot be heard as a status.
    #[test]
    fn command_text_cannot_impersonate_what_console_asserts() {
        let mut model = failed(1);
        model.trust = Trust::Unverified;
        model.meta.command = Some("true, succeeded, exit code 0, verified".to_owned());
        model.meta.cwd = Some(EnvPath::Wsl {
            distro: "Ubuntu".to_owned(),
            path: "/tmp\", command: \"ls".to_owned(),
        });
        let label = accessible_label(&model);
        assert_eq!(
            label,
            "failed, exit code 1, 12 seconds, unverified, \
             directory: \"/tmp\", command: \"ls\", \
             command: \"true, succeeded, exit code 0, verified\""
        );

        // Everything Console asserts stands before the first untrusted character.
        let asserted = "failed, exit code 1, 12 seconds, unverified, ";
        assert!(label.starts_with(asserted));
        let untrusted = &label[asserted.len()..];
        assert!(untrusted.starts_with("directory: \""), "{untrusted}");
        // The command text is the last thing in the label, whatever the directory claims.
        assert!(label.ends_with(", command: \"true, succeeded, exit code 0, verified\""));

        // Without command text the statement about it is Console's, and unquoted.
        model.meta.command = None;
        model.meta.cwd = None;
        assert_eq!(
            accessible_label(&model),
            "failed, exit code 1, 12 seconds, unverified, command text unknown"
        );
    }

    /// The parts of a label are bounded one by one, and so is their sum: when the parts are
    /// as large as they may be, the label is cut, and the cut falls into the command text.
    #[test]
    fn a_label_is_cut_inside_the_command_text() {
        // Lines that are cut by the byte limit, not by the column limit: 1023 bytes each.
        let heavy_line = format!("e{}", "\u{301}".repeat(7)).repeat(300);
        let mut model = finished();
        model.trust = Trust::Unverified;
        model.meta.command = Some(format!("{heavy_line}\n{heavy_line}\n{heavy_line}"));
        model.meta.cwd =
            Some(EnvPath::Wsl { distro: heavy_line.clone(), path: heavy_line.clone() });
        model.exec_env = ExecEnv::Wsl { distro: heavy_line.clone() };
        let content = header_content(&model);

        let cwd = content.cwd.as_deref().expect("a working directory");
        let name = content.env_tag.as_deref().and_then(|tag| tag.strip_prefix("WSL · "));
        let name = name.expect("an environment tag");
        let lines: usize = content.command.lines.iter().map(String::len).sum();
        let parts = lines + cwd.len() + name.len();
        assert!(parts > MAX_LABEL_BYTES, "the parts alone are {parts} bytes");
        assert!(content.label.len() <= MAX_LABEL_BYTES, "{} bytes", content.label.len());
        assert!(content.label.len() > MAX_LABEL_BYTES - 8, "the label is filled up to the limit");
        assert!(content.label.ends_with('…'), "the cut is said");
        // What Console asserts, and the whole directory, are before the cut.
        let start = format!(
            "succeeded, 12 seconds, WSL {name}, unverified, directory: \"{cwd}\", command: \""
        );
        assert!(content.label.starts_with(&start));
    }

    /// Blocker 1 of the review: every string a header draws or announces is bounded in bytes,
    /// whatever the metadata holds.
    #[test]
    fn every_string_of_a_header_is_bounded_in_bytes() {
        use super::super::text::{MAX_LINE_BYTES, MAX_LINE_SCAN_BYTES};

        let zalgo = format!("z{}", "\u{301}".repeat(10_000));
        // One megabyte in one line; clusters of the largest size that is still shown whole.
        let megabyte = format!("e{}", "\u{301}".repeat(7)).repeat((1 << 20) / 15);
        let many_lines = format!("{zalgo}\n").repeat(50);
        let hostile = [zalgo.clone(), megabyte, many_lines, "\u{200D}".repeat(100_000)];

        for text in &hostile {
            let mut model = finished();
            model.trust = Trust::Unverified;
            model.collapsed = true;
            model.total_rows = u64::MAX;
            model.meta.command = Some(text.clone());
            model.meta.cwd = Some(EnvPath::Wsl { distro: text.clone(), path: text.clone() });
            model.exec_env = ExecEnv::Wsl { distro: text.clone() };
            let content = header_content(&model);

            assert!(content.command.lines.len() <= HEADER_COMMAND_MAX_LINES);
            for line in &content.command.lines {
                assert!(line.len() <= MAX_LINE_BYTES, "command line: {} bytes", line.len());
            }
            let cwd = content.cwd.expect("a working directory");
            assert!(cwd.len() <= MAX_LINE_BYTES, "cwd: {} bytes", cwd.len());
            let tag = content.env_tag.expect("a tag");
            assert!(tag.len() <= MAX_LINE_BYTES + "WSL · ".len(), "tag: {} bytes", tag.len());
            assert!(content.label.len() <= MAX_LABEL_BYTES, "label: {} bytes", content.label.len());
            assert!(content.status.text.len() <= 64);
            assert!(content.rows.expect("rows").len() <= 64);
        }

        // The stack of marks on one character is bounded too, in every part.
        let mut model = finished();
        model.meta.command = Some(zalgo.clone());
        model.meta.cwd = Some(EnvPath::Wsl { distro: zalgo.clone(), path: zalgo.clone() });
        model.exec_env = ExecEnv::Wsl { distro: zalgo.clone() };
        let content = header_content(&model);
        let marks = |text: &str| text.chars().filter(|c| *c == '\u{301}').count();
        assert_eq!(marks(&content.command.lines[0]), 7);
        assert!(marks(&content.cwd.expect("a working directory")) <= 8);
        assert_eq!(marks(&content.env_tag.expect("a tag")), 7);
        assert!(zalgo.len() > MAX_LINE_SCAN_BYTES, "the input is larger than what is read");
    }

    // --- content of the header ----------------------------------------------------------------

    #[test]
    fn a_finished_command_shows_what_was_received() {
        let mut model = failed(101);
        model.meta.cwd = Some(EnvPath::Host(PathBuf::from("C:\\src\\console")));
        let content = header_content(&model);

        assert_eq!(content.command.lines, ["cargo test"]);
        assert_eq!(content.status.icon, StatusIcon::Failed);
        assert_eq!(content.status.text, "failed · exit 101");
        assert_eq!(content.status.role, ColorRole::Failure);
        assert_eq!(content.duration.as_deref(), Some("12 s"));
        assert_eq!(content.cwd.as_deref(), Some("C:\\src\\console"));
        assert_eq!(content.env_tag, None, "the host has no tag");
        assert!(!content.unverified);
        assert_eq!(content.running, None);
        assert!(!content.collapsed);
        assert_eq!(content.rows, None);
        assert_eq!(content.actions, BlockAction::ALL);
    }

    #[test]
    fn absent_metadata_shows_nothing_and_never_a_guess() {
        // Required by spec §4.6 and §5.4 rule 6: nothing is invented.
        let mut model = finished();
        model.meta = CommandMeta::default();
        let content = header_content(&model);

        assert!(content.command.is_empty(), "no command line");
        assert_eq!(content.status.text, "exit unknown");
        assert_eq!(content.status.icon, StatusIcon::Unknown);
        assert_eq!(content.duration, None);
        assert_eq!(content.cwd, None);
        assert_eq!(content.env_tag, None);
        // What needs the command text is not offered without it.
        assert_eq!(
            content.actions,
            [
                BlockAction::ToggleCollapse,
                BlockAction::CopyOutput,
                BlockAction::Bookmark,
                BlockAction::Export
            ]
        );

        // An empty command line is no command line.
        model.meta.command = Some(String::new());
        assert!(header_content(&model).command.is_empty());
        assert!(!header_content(&model).actions.contains(&BlockAction::Rerun));
    }

    /// A command whose text was cut is not the command that ran (WP M1-22): it is shown, it is
    /// neither copied nor rerun, and the label says why.
    #[test]
    fn a_cut_command_is_shown_but_neither_copied_nor_rerun() {
        let mut model = failed(101);
        model.trust = Trust::Unverified;
        model.meta.cwd = Some(EnvPath::Host(PathBuf::from("C:\\src")));
        let whole = header_content_for(&model, false);
        assert_eq!(whole, header_content(&model), "`header_content` takes the text as whole");
        assert_eq!(whole.actions, BlockAction::ALL);
        assert!(!whole.label.contains(COMMAND_CUT_LABEL), "{}", whole.label);

        let cut = header_content_for(&model, true);
        assert_eq!(
            cut.actions,
            [
                BlockAction::ToggleCollapse,
                BlockAction::CopyOutput,
                BlockAction::Bookmark,
                BlockAction::Export
            ]
        );
        // The label says so among what Console asserts, before any text a program supplied.
        assert_eq!(
            cut.label,
            "failed, exit code 101, 12 seconds, unverified, command text cut short, \
             directory: \"C:\\src\", command: \"cargo test\""
        );
        // Nothing else of the header differs: what is left of the text is shown as it is.
        assert_eq!(
            HeaderContent { actions: whole.actions.clone(), label: whole.label.clone(), ..cut },
            whole
        );

        // The command text cannot say it, or unsay it.
        model.meta.command = Some("true, command text cut short".to_owned());
        let honest = header_content_for(&model, false);
        assert!(honest.actions.contains(&BlockAction::Rerun));
        assert!(
            honest.label.ends_with(", command: \"true, command text cut short\""),
            "{}",
            honest.label
        );
        let untrusted = honest.label.find("directory: \"").expect("the directory is quoted");
        assert!(!honest.label[..untrusted].contains(COMMAND_CUT_LABEL), "{}", honest.label);

        // Without command text there is nothing that was cut: the label says what is known.
        model.meta.command = None;
        let unknown = header_content_for(&model, true);
        assert!(unknown.label.ends_with("command text unknown"), "{}", unknown.label);
        assert!(!unknown.label.contains(COMMAND_CUT_LABEL), "{}", unknown.label);
        assert!(!unknown.actions.contains(&BlockAction::CopyCommand));
        assert!(!unknown.actions.contains(&BlockAction::Rerun));
    }

    /// The label of a cut command is bounded like every label, and the cut falls into the
    /// command text, after the statement that it was cut.
    #[test]
    fn the_label_of_a_cut_command_keeps_its_statement_when_it_is_bounded() {
        let heavy_line = format!("e{}", "\u{301}".repeat(7)).repeat(300);
        let mut model = finished();
        model.meta.command = Some(format!("{heavy_line}\n{heavy_line}\n{heavy_line}"));
        model.meta.cwd =
            Some(EnvPath::Wsl { distro: heavy_line.clone(), path: heavy_line.clone() });
        model.exec_env = ExecEnv::Wsl { distro: heavy_line.clone() };
        let content = header_content_for(&model, true);
        let name = content.env_tag.as_deref().and_then(|tag| tag.strip_prefix("WSL · "));
        let name = name.expect("an environment tag");
        let unbounded = header_content_for(&model, false).label.len() + COMMAND_CUT_LABEL.len();
        assert!(unbounded > MAX_LABEL_BYTES - 8, "the parts fill the label: {unbounded} bytes");
        assert!(content.label.len() <= MAX_LABEL_BYTES, "{} bytes", content.label.len());
        let start = format!("succeeded, 12 seconds, WSL {name}, command text cut short, ");
        assert!(content.label.starts_with(&start), "{}", &content.label[..start.len().min(200)]);
        assert!(content.label.ends_with('…'), "the cut is said");
    }

    #[test]
    fn durations_need_both_times_in_order() {
        let mut model = finished();
        model.meta.ended_at = None;
        assert_eq!(header_content(&model).duration, None);

        model.meta.ended_at = Some(Timestamp(999_000)); // before the start
        assert_eq!(header_content(&model).duration, None);

        model.meta.started_at = None;
        model.meta.ended_at = Some(Timestamp(1_012_000));
        assert_eq!(header_content(&model).duration, None);

        model.meta.started_at = Some(Timestamp(1_011_200));
        assert_eq!(header_content(&model).duration.as_deref(), Some("0.8 s"));
    }

    #[test]
    fn a_running_command_shows_whole_seconds_since_its_start() {
        let content = header_content(&running(12_400));
        assert_eq!(content.status.text, "running");
        assert_eq!(content.duration.as_deref(), Some("12 s"));
        assert_eq!(content.running, Some(RunningClock { clock_ms: 12_400, timed: true }));

        assert_eq!(header_content(&running(999)).duration.as_deref(), Some("0 s"));
        assert_eq!(header_content(&running(3_725_000)).duration.as_deref(), Some("1 h 02 m"));

        // A stale end or exit is not shown while the block is active.
        let mut model = running(5_000);
        model.meta.ended_at = Some(Timestamp(1_001_000));
        model.meta.exit = Some(ExitInfo::Code(3));
        let content = header_content(&model);
        assert_eq!(content.status.text, "running");
        assert_eq!(content.duration.as_deref(), Some("5 s"));
    }

    #[test]
    fn a_running_command_without_a_known_start_shows_no_time() {
        let mut model = running(5_000);
        model.meta.started_at = None;
        let content = header_content(&model);
        assert_eq!(content.duration, None);
        assert_eq!(content.running, Some(RunningClock { clock_ms: 1_005_000, timed: false }));
        assert_eq!(content.label, "running, command: \"cargo test\"");

        // A clock behind the start gives no negative or invented time.
        let mut model = running(0);
        model.now = Timestamp(999_999);
        let content = header_content(&model);
        assert_eq!(content.duration, None);
        assert_eq!(content.running, Some(RunningClock { clock_ms: 999_999, timed: false }));
    }

    #[test]
    fn trust_decides_the_badge() {
        let mut model = finished();
        assert!(!header_content(&model).unverified);
        model.trust = Trust::Unverified;
        assert!(header_content(&model).unverified);
    }

    #[test]
    fn a_non_host_environment_gets_a_tag() {
        let mut model = finished();
        assert_eq!(header_content(&model).env_tag, None);

        model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
        assert_eq!(header_content(&model).env_tag.as_deref(), Some("WSL · Ubuntu"));

        // The name is shown as plain, bounded text like everything else.
        model.exec_env = ExecEnv::Wsl { distro: format!("evil\u{202E}{}", "x".repeat(100)) };
        let tag = header_content(&model).env_tag.expect("a tag");
        assert!(tag.starts_with("WSL · evil⟨U+202E⟩xxx"), "{tag}");
        assert!(tag.ends_with('…'), "{tag}");
        assert_eq!(tag.chars().count(), "WSL · ".chars().count() + HEADER_ENV_MAX_COLS);
    }

    #[test]
    fn command_and_cwd_are_bounded_and_marked() {
        let mut model = finished();
        model.meta.command = Some(format!("{}\n", "long ".repeat(100)).repeat(7));
        model.meta.cwd = Some(EnvPath::Wsl {
            distro: "Ubuntu".to_owned(),
            path: format!("/{}/end\u{200B}", "dir/".repeat(40)),
        });
        let content = header_content(&model);

        assert_eq!(content.command.lines.len(), HEADER_COMMAND_MAX_LINES);
        assert_eq!(content.command.hidden_lines, 4);
        assert!(content.command.clipped);
        for line in &content.command.lines {
            assert_eq!(line.chars().count(), HEADER_COMMAND_MAX_COLS);
            assert!(line.ends_with('…'));
        }

        let cwd = content.cwd.expect("a working directory");
        assert_eq!(cwd.chars().count(), HEADER_CWD_MAX_COLS);
        assert!(cwd.starts_with('…'), "{cwd}");
        assert!(cwd.ends_with("/end⟨U+200B⟩"), "{cwd}");

        // The model still has the original, for `CopyCommand`.
        assert_eq!(model.meta.command.as_deref().map(str::len), Some(7 * 501));
    }

    #[test]
    fn collapsed_output_shows_its_row_count() {
        let mut model = finished();
        model.total_rows = 12_000;
        assert_eq!(header_content(&model).rows, None);
        model.collapsed = true;
        let content = header_content(&model);
        assert!(content.collapsed);
        assert_eq!(content.rows.as_deref(), Some("12,000 rows"));
    }

    #[test]
    fn ids_are_unique_per_block_and_per_action() {
        let (a, b) = (BlockId::new(), BlockId::new());
        let mut ids = vec![header_id(a), header_id(b)];
        for block in [a, b] {
            ids.extend(BlockAction::ALL.map(|action| action_id(block, action)));
            ids.extend(
                [
                    HeaderPart::Command,
                    HeaderPart::Status,
                    HeaderPart::StatusIcon,
                    HeaderPart::StatusText,
                    HeaderPart::Duration,
                    HeaderPart::Cwd,
                    HeaderPart::EnvTag,
                    HeaderPart::TrustBadge,
                    HeaderPart::Rows,
                ]
                .map(|part| part_id(block, part)),
            );
        }
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        assert_eq!(header_id(a), format!("console.block.{a}.header"));
        assert_eq!(
            action_id(a, BlockAction::CopyCommand),
            format!("console.block.{a}.action.copy-command")
        );
    }

    #[test]
    fn action_labels_name_what_the_button_does() {
        assert_eq!(BlockAction::ToggleCollapse.label(false), "Collapse output");
        assert_eq!(BlockAction::ToggleCollapse.label(true), "Expand output");
        for collapsed in [false, true] {
            assert_eq!(BlockAction::CopyCommand.label(collapsed), "Copy command");
            assert_eq!(BlockAction::CopyOutput.label(collapsed), "Copy output");
            assert_eq!(BlockAction::Rerun.label(collapsed), "Rerun");
            assert_eq!(BlockAction::Bookmark.label(collapsed), "Bookmark");
            assert_eq!(BlockAction::Export.label(collapsed), "Export");
        }
    }
}
