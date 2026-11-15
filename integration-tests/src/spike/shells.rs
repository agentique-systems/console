//! Which shells and tools this machine has (spec §14.2, §10.5), through the platform's own
//! detection (`console_platform::profiles`). Nothing here starts a process, so `wsl.exe` is
//! never run, and a bare `bash` (on Windows that can be the WSL launcher) is never resolved.

use std::path::{Path, PathBuf};

use console_domain::{ExecEnv, LaunchSpec};
use console_platform::profiles::{Detection, ProfileSource, ShellFamily};

/// The shells of spec §14.3 Spike A.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Shell {
    /// PowerShell 7 (`pwsh`).
    Pwsh,
    /// Windows PowerShell 5.1.
    WindowsPowerShell,
    /// Bash: Git Bash or MSYS2 on Windows, the system's bash elsewhere.
    Bash,
    /// `cmd.exe`: prompt-level integration (spec §5.4 table).
    Cmd,
    /// Zsh.
    Zsh,
    /// fish.
    Fish,
}

impl Shell {
    /// Every shell, in the order of the result matrix.
    pub const ALL: [Shell; 6] =
        [Shell::Pwsh, Shell::WindowsPowerShell, Shell::Bash, Shell::Cmd, Shell::Zsh, Shell::Fish];

    /// The name used in row names and in the result document.
    pub fn name(self) -> &'static str {
        match self {
            Shell::Pwsh => "pwsh",
            Shell::WindowsPowerShell => "powershell",
            Shell::Bash => "bash",
            Shell::Cmd => "cmd",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
        }
    }

    /// The shell with this name.
    pub fn by_name(name: &str) -> Option<Shell> {
        Shell::ALL.into_iter().find(|shell| shell.name() == name)
    }

    /// The family detection files it under.
    pub fn family(self) -> ShellFamily {
        match self {
            Shell::Pwsh => ShellFamily::Pwsh,
            Shell::WindowsPowerShell => ShellFamily::WindowsPowerShell,
            Shell::Bash => ShellFamily::Bash,
            Shell::Cmd => ShellFamily::Cmd,
            Shell::Zsh => ShellFamily::Zsh,
            Shell::Fish => ShellFamily::Fish,
        }
    }

    /// Whether the shell has rows on the operating system named `os`
    /// (`std::env::consts::OS`). Windows PowerShell and cmd exist on Windows only; zsh and
    /// fish have rows everywhere, so that a machine without them says so (spec §14.3: "zsh,
    /// bash, fish boundaries").
    pub fn has_rows_on(self, os: &str) -> bool {
        match self {
            Shell::WindowsPowerShell | Shell::Cmd => os == "windows",
            Shell::Pwsh | Shell::Bash | Shell::Zsh | Shell::Fish => true,
        }
    }
}

/// A shell that was found, with the launch specification of its detected profile: what the
/// daemon starts for that profile (spec §10.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The shell.
    pub shell: Shell,
    /// Its profile id, for example `host:git-bash`.
    pub profile: String,
    /// Program and arguments. `cwd` is `None`.
    pub launch: LaunchSpec,
    /// The version detection read from metadata, if any.
    pub version: Option<String>,
}

/// The shells and tools of this machine.
#[derive(Debug, Clone)]
pub struct Machine {
    detection: Detection,
}

impl Machine {
    /// Reads files, the environment, and on Windows the registry; starts nothing.
    pub fn detect() -> Machine {
        Machine { detection: console_platform::profiles::detect() }
    }

    /// The shell, or why it has no session on this machine (the text of a `SKIP` row).
    pub fn find(&self, shell: Shell) -> Result<Found, String> {
        self.detection
            .profiles
            .iter()
            .find(|profile| {
                profile.family == shell.family()
                    && profile.source != ProfileSource::Wsl
                    && profile.launch.env == ExecEnv::Host
                    && Path::new(&profile.launch.program).is_absolute()
            })
            .map(|profile| Found {
                shell,
                profile: profile.id.clone(),
                launch: profile.launch.clone(),
                version: profile.version.clone(),
            })
            .ok_or_else(|| format!("not installed: no {} profile was detected", shell.name()))
    }

    /// A program by its file name without extension (`vim`, `less`): on the search path of
    /// this process, else next to a detected bash (Git for Windows ships `vim` and `less` in
    /// `usr\bin`, which is not on the Windows search path).
    pub fn tool(&self, name: &str) -> Option<String> {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let mut directories: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        if let Ok(bash) = self.find(Shell::Bash) {
            let program = Path::new(&bash.launch.program);
            if let Some(bin) = program.parent() {
                directories.push(bin.to_path_buf());
                if let Some(root) = bin.parent() {
                    directories.push(root.join("usr").join("bin"));
                }
            }
        }
        directories
            .into_iter()
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(&file))
            .find(|candidate| candidate.is_file())
            .map(|candidate| candidate.to_string_lossy().into_owned())
    }

    /// One line per shell for the result document: where it is, or that it is missing.
    pub fn describe(&self) -> Vec<String> {
        Shell::ALL
            .into_iter()
            .map(|shell| match self.find(shell) {
                Ok(found) => format!(
                    "{}: `{}` {} (profile `{}`{})",
                    shell.name(),
                    found.launch.program,
                    found.launch.args.join(" "),
                    found.profile,
                    found.version.map_or_else(String::new, |version| format!(", {version}")),
                ),
                Err(reason) => format!("{}: {reason}", shell.name()),
            })
            .collect()
    }
}

/// A Windows path as Git Bash names it (`C:\a\b` is `/c/a/b`); any other path with forward
/// slashes.
pub fn msys_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let drive = char::from(bytes[0]).to_ascii_lowercase();
        format!("/{drive}{}", path[2..].replace('\\', "/"))
    } else {
        path.replace('\\', "/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_become_msys_paths() {
        assert_eq!(
            msys_path(r"C:\Program Files\Git\bin\bash.exe"),
            "/c/Program Files/Git/bin/bash.exe"
        );
        assert_eq!(msys_path("/usr/bin/bash"), "/usr/bin/bash");
    }

    #[test]
    fn names_are_unique_and_round_trip() {
        for shell in Shell::ALL {
            assert_eq!(Shell::by_name(shell.name()), Some(shell));
        }
        assert_eq!(Shell::by_name("sh"), None);
        // Windows-only shells have no rows elsewhere; the others have rows everywhere.
        assert!(!Shell::Cmd.has_rows_on("linux") && Shell::Cmd.has_rows_on("windows"));
        assert!(Shell::Fish.has_rows_on("windows") && Shell::Zsh.has_rows_on("macos"));
    }

    /// Detection starts nothing, so this is safe on any machine; whatever it finds must be a
    /// host program with an absolute path.
    #[test]
    fn found_shells_are_host_programs_with_absolute_paths() {
        let machine = Machine::detect();
        for shell in Shell::ALL {
            if let Ok(found) = machine.find(shell) {
                assert!(Path::new(&found.launch.program).is_absolute(), "{found:?}");
                assert_eq!(found.launch.env, ExecEnv::Host);
                assert_eq!(found.launch.cwd, None);
            }
        }
        assert_eq!(machine.describe().len(), Shell::ALL.len());
    }
}
