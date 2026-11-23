//! The words a pane shows about its surface and kernel (spec §3.1, §3.2, §3.4, §8.5).
//!
//! Pure functions, so every string is tested without a window. Text from outside the process
//! (a surface title, a working directory) is bounded and its hidden characters are made visible
//! ([`display_line`], [`display_cwd`]).

use console_domain::env::EnvPath;
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState};
use console_domain::time::Timestamp;

use crate::cell::display_cwd;
use crate::daemon::display_line;
use crate::editor::Prompt;

/// Columns of a surface title a pane header shows.
pub const TITLE_MAX_COLS: usize = 80;
/// Columns of the working directory a pane header shows; a longer path keeps its end.
pub const PANE_CWD_MAX_COLS: usize = 80;
/// Columns of a live cell's title (OSC 0/2) shown above its screen.
pub const LIVE_TITLE_MAX_COLS: usize = 120;

/// What the pane header says while no surface is placed (spec §3.1).
pub const NO_SURFACE: &str = "No notebook";

/// The kernel as a pane header names it: the program's name without directory and `.exe`,
/// the integration level when it is not Full (spec §4.2), and the state when the kernel is
/// not simply there (spec §6.6). For example `pwsh`, `cmd (prompt level)`,
/// `pwsh · starting`, `bash · ended`.
#[must_use]
pub fn kernel_label(info: &KernelSessionInfo) -> String {
    let mut label = kernel_name(info);
    match info.level {
        KernelLevel::Full => {}
        KernelLevel::Prompt => label.push_str(" (prompt level)"),
        KernelLevel::Raw => label.push_str(" (raw)"),
    }
    let state = match info.state {
        KernelState::Starting => Some("starting"),
        KernelState::Idle | KernelState::Busy(_) => None,
        KernelState::Ending(_) => Some("ending"),
        KernelState::Ended(_) => Some("ended"),
        KernelState::Failed(_) => Some("failed to start"),
        KernelState::Lost(_) => Some("lost"),
    };
    if let Some(state) = state {
        label.push_str(" · ");
        label.push_str(state);
    }
    label
}

/// The kernel's program name without directory and `.exe`, as the input editor's prompt shows
/// it (spec §3.3 "Prompt line"): `pwsh`, `bash`, `cmd`.
#[must_use]
pub fn kernel_name(info: &KernelSessionInfo) -> String {
    let program = &info.launch.program;
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = match name.len().checked_sub(4) {
        Some(stem) if name.is_char_boundary(stem) && name[stem..].eq_ignore_ascii_case(".exe") => {
            &name[..stem]
        }
        _ => name,
    };
    display_line(name, 40)
}

/// The input editor's prompt (spec §3.3 "Prompt line"): the kernel's name and its current
/// directory; nothing while no kernel is known.
#[must_use]
pub fn editor_prompt(kernel: Option<&KernelSessionInfo>) -> Prompt {
    let Some(kernel) = kernel else { return Prompt::default() };
    Prompt {
        kernel: kernel_name(kernel),
        cwd: kernel.cwd.as_ref().map(|cwd| display_cwd(cwd, PANE_CWD_MAX_COLS)).unwrap_or_default(),
    }
}

/// The pane header (spec §3.1: "API SERVER · pwsh · C:\src\api"): the surface's title, the
/// kernel, and the kernel's working directory, the parts that are known.
#[must_use]
pub fn pane_header(title: Option<&str>, kernel: Option<&KernelSessionInfo>) -> String {
    let Some(title) = title else { return NO_SURFACE.to_owned() };
    let mut parts = vec![display_line(title, TITLE_MAX_COLS)];
    if let Some(kernel) = kernel {
        parts.push(kernel_label(kernel));
        parts.extend(
            kernel
                .cwd
                .as_ref()
                .map(|cwd: &EnvPath| display_cwd(cwd, PANE_CWD_MAX_COLS))
                .filter(|cwd| !cwd.is_empty()),
        );
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" · ")
}

/// A point in time as the local wall-clock time `21:04:12` (spec §3.2: "background output
/// 21:04:12"). A time outside the calendar's range is `time unknown`.
#[must_use]
pub fn local_time(at: Timestamp) -> String {
    let millis = i64::try_from(at.0).unwrap_or(i64::MAX);
    match jiff::Timestamp::from_millisecond(millis) {
        Ok(utc) => utc.to_zoned(jiff::tz::TimeZone::system()).strftime("%H:%M:%S").to_string(),
        Err(_) => "time unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use console_domain::env::ExecEnv;
    use console_domain::ids::{KernelSessionId, RunId, SurfaceId};
    use console_domain::kernel::{FailureReason, KernelExit, LaunchSpec, LostReason, TerminalSize};

    use super::*;

    fn kernel(program: &str, level: KernelLevel, state: KernelState) -> KernelSessionInfo {
        KernelSessionInfo {
            id: KernelSessionId::new(),
            surface: SurfaceId::new(),
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: program.to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level,
            },
            level,
            state,
            size: TerminalSize::new(80, 24).unwrap(),
            cwd: Some(EnvPath::Host(PathBuf::from("C:\\src\\api"))),
            fallback_run: None,
            wsl: None,
        }
    }

    #[test]
    fn a_kernel_is_named_by_its_program() {
        let named = |program| kernel_label(&kernel(program, KernelLevel::Full, KernelState::Idle));
        assert_eq!(named("C:\\Program Files\\PowerShell\\7\\pwsh.exe"), "pwsh");
        assert_eq!(
            named("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.EXE"),
            "powershell"
        );
        assert_eq!(named("/usr/bin/bash"), "bash");
        assert_eq!(named("cmd.exe"), "cmd");
        assert_eq!(named("zsh"), "zsh");
        assert_eq!(named("exe"), "exe");
        assert_eq!(named("a\u{202E}b.exe"), "a⟨U+202E⟩b", "hidden characters are shown");
    }

    #[test]
    fn the_editor_prompt_names_the_kernel_and_its_directory() {
        let info = kernel(
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            KernelLevel::Full,
            KernelState::Idle,
        );
        assert_eq!(editor_prompt(Some(&info)).text(), "pwsh C:\\src\\api > ");
        let raw = kernel("cmd.exe", KernelLevel::Raw, KernelState::Starting);
        assert_eq!(editor_prompt(Some(&raw)).kernel, "cmd", "the level and state are the header's");
        assert_eq!(editor_prompt(None).text(), "> ");
    }

    #[test]
    fn the_level_and_state_are_said_when_they_matter() {
        let label = |level, state| kernel_label(&kernel("cmd.exe", level, state));
        assert_eq!(label(KernelLevel::Prompt, KernelState::Idle), "cmd (prompt level)");
        assert_eq!(label(KernelLevel::Raw, KernelState::Busy(RunId::new())), "cmd (raw)");
        assert_eq!(label(KernelLevel::Full, KernelState::Starting), "cmd · starting");
        assert_eq!(label(KernelLevel::Full, KernelState::Ending(None)), "cmd · ending");
        assert_eq!(
            label(KernelLevel::Full, KernelState::Ended(KernelExit::Code(0))),
            "cmd · ended"
        );
        assert_eq!(
            label(KernelLevel::Full, KernelState::Failed(FailureReason::ProgramNotFound)),
            "cmd · failed to start"
        );
        assert_eq!(label(KernelLevel::Full, KernelState::Lost(LostReason::HostLost)), "cmd · lost");
    }

    #[test]
    fn the_pane_header_names_surface_kernel_and_directory() {
        let info = kernel("pwsh.exe", KernelLevel::Full, KernelState::Idle);
        assert_eq!(
            pane_header(Some("API server"), Some(&info)),
            "API server · pwsh · C:\\src\\api"
        );
        assert_eq!(pane_header(Some("API server"), None), "API server");
        assert_eq!(pane_header(None, Some(&info)), NO_SURFACE);
        let mut no_cwd = info.clone();
        no_cwd.cwd = None;
        assert_eq!(pane_header(Some("Notes"), Some(&no_cwd)), "Notes · pwsh");
        // A title from outside is one bounded line.
        let header = pane_header(Some(&format!("x\n{}", "y".repeat(500))), None);
        assert!(header.chars().count() <= TITLE_MAX_COLS, "{header}");
        assert!(!header.contains('\n'));
    }

    #[test]
    fn local_times_are_hours_minutes_seconds() {
        let shown = local_time(Timestamp(1_700_000_000_000));
        assert_eq!(shown.len(), 8, "{shown}");
        assert_eq!(shown.as_bytes()[2], b':');
        assert_eq!(shown.as_bytes()[5], b':');
        assert_eq!(local_time(Timestamp(u64::MAX)), "time unknown");
    }
}
