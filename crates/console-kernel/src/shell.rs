//! The shells this crate integrates (spec §4.2: Full level for PowerShell 7, Windows PowerShell
//! 5.1, bash, zsh, and fish; Prompt level for cmd.exe and for the shells where Full fails Spike
//! K, ADR-102; §13.1 rule 5: integration is per shell, not per OS).

/// A shell Console has an integration for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellKind {
    /// PowerShell 7 (`pwsh`).
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    /// bash. On a Windows host an MSYS2 or Cygwin build (Git Bash), which runs at Prompt level.
    Bash,
    /// zsh.
    Zsh,
    /// fish.
    Fish,
    /// The Windows command interpreter (`cmd.exe`): Prompt level only (spec §4.4 table, §13.6).
    Cmd,
}

impl ShellKind {
    /// The shell a program is, judged by its file name (`pwsh`, `pwsh.exe`, `/usr/bin/bash`,
    /// `C:\Program Files\Git\bin\bash.exe`, `C:\Windows\System32\cmd.exe`, …; letter case is
    /// ignored on the name). `None` for any other program, which runs at Raw level (spec §4.2).
    ///
    /// `System32\bash.exe` (and `Sysnative`, `SysWOW64`) is the WSL launcher, not a bash, and
    /// is `None` (WSL2 kernels go through the WSL agent, spec §6.10).
    pub fn detect(program: &str) -> Option<ShellKind> {
        let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let lower = name.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        let directory = program[..program.len() - name.len()].to_ascii_lowercase();
        let windows_dir = ["\\system32\\", "\\sysnative\\", "\\syswow64\\"]
            .iter()
            .any(|dir| directory.replace('/', "\\").ends_with(dir));
        match stem {
            "pwsh" => Some(ShellKind::Pwsh),
            "powershell" => Some(ShellKind::WindowsPowerShell),
            "bash" if windows_dir => None,
            "bash" => Some(ShellKind::Bash),
            "zsh" => Some(ShellKind::Zsh),
            "fish" => Some(ShellKind::Fish),
            "cmd" => Some(ShellKind::Cmd),
            _ => None,
        }
    }

    /// The name the kernel reports in `hello`.
    pub fn name(self) -> &'static str {
        match self {
            ShellKind::Pwsh => "pwsh",
            ShellKind::WindowsPowerShell => "powershell",
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
            ShellKind::Cmd => "cmd",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shells_are_recognised_by_file_name() {
        for (program, kind) in [
            ("pwsh", Some(ShellKind::Pwsh)),
            ("C:\\Users\\u\\.dotnet\\tools\\pwsh.exe", Some(ShellKind::Pwsh)),
            ("/usr/bin/pwsh", Some(ShellKind::Pwsh)),
            (
                "C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
                Some(ShellKind::WindowsPowerShell),
            ),
            ("C:\\Program Files\\Git\\bin\\bash.exe", Some(ShellKind::Bash)),
            ("/bin/bash", Some(ShellKind::Bash)),
            ("/usr/bin/zsh", Some(ShellKind::Zsh)),
            ("/opt/homebrew/bin/fish", Some(ShellKind::Fish)),
            ("C:\\Windows\\System32\\bash.exe", None),
            ("C:/Windows/Sysnative/BASH.EXE", None),
            ("C:\\Windows\\System32\\cmd.exe", Some(ShellKind::Cmd)),
            ("C:\\WINDOWS\\system32\\CMD.EXE", Some(ShellKind::Cmd)),
            ("/usr/bin/python3", None),
            ("bashful", None),
            ("cmdlet.exe", None),
        ] {
            assert_eq!(ShellKind::detect(program), kind, "{program}");
        }
    }
}
