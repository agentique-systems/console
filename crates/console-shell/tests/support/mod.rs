//! Helpers shared by the test binaries that start interpreters without a pseudoterminal
//! (`hygiene`, `piped`).

use std::path::PathBuf;
use std::process::Command;

/// Whether the tests run on Windows. A run-time question on purpose: the answer only picks
/// which interpreter to look for.
pub fn on_windows() -> bool {
    std::env::consts::OS == "windows"
}

/// Finds `name` (with the platform's executable suffix) on `PATH`.
pub fn on_path(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(&file)).find(|candidate| candidate.is_file())
}

/// Git for Windows' bash. On Windows `bash` is never taken from `PATH`: `System32\bash.exe`
/// is the WSL launcher.
pub fn git_bash() -> PathBuf {
    let programs = std::env::var_os("ProgramFiles").unwrap_or("C:\\Program Files".into());
    PathBuf::from(programs).join("Git").join("bin").join("bash.exe")
}

/// Makes `command` start without a console window on Windows, whatever console the test
/// runner has or lacks (the machine is in use: nothing may open a window). The one piece of
/// conditional compilation in these tests: the flag exists only on Windows.
pub fn no_window(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000);
    command
}
