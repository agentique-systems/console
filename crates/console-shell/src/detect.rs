//! Which shell a program is, judged by its file name (spec §5.4 injection table).

/// The shells Console knows how to integrate (spec §5.4 injection table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellKind {
    /// GNU bash, including Git Bash and MSYS2 bash on Windows.
    Bash,
    /// zsh.
    Zsh,
    /// fish.
    Fish,
    /// PowerShell 7 or later (`pwsh`).
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    /// `cmd.exe`.
    Cmd,
    /// Anything else: started as given, without integration.
    Unknown,
}

/// Names the shell behind `program`, looking only at the file name.
///
/// Any path syntax works (`C:\…\pwsh.exe`, `/usr/bin/zsh`, `\\wsl$\Ubuntu\bin\bash`,
/// `/mnt/c/Windows/System32/cmd.exe`): both `/` and `\` separate components. A trailing
/// `.exe` and a leading `-` (the login-shell convention for `argv[0]`) are ignored, and the
/// comparison ignores ASCII case. `sh` is [`ShellKind::Unknown`]: it may be any shell.
///
/// One `bash.exe` is not bash: the one in Windows' system directory (`System32`, `Sysnative`,
/// `SysWOW64`) is the WSL launcher. It starts a shell inside a distribution and takes none
/// of bash's options, so it is [`ShellKind::Unknown`] here and is never given `--init-file`.
///
/// This function sees only the text. A bare `bash` or `bash.exe` is [`ShellKind::Bash`], and
/// on Windows that name could resolve to the WSL launcher: **callers on Windows must pass the
/// resolved path of the program.** [`plan_injection`](crate::plan_injection) backs this up
/// and plans no injection for a bare bash in a Windows session.
pub fn detect_shell(program: &str) -> ShellKind {
    let mut components = program.rsplit(['/', '\\']);
    let name = components.next().unwrap_or(program);
    let directory = components.next().unwrap_or_default();
    let in_system_directory = ["system32", "sysnative", "syswow64"]
        .iter()
        .any(|system| directory.eq_ignore_ascii_case(system));
    let name = name.strip_prefix('-').unwrap_or(name);
    let mut name = name.to_ascii_lowercase();
    if let Some(stem) = name.strip_suffix(".exe") {
        name = stem.to_owned();
    }
    match name.as_str() {
        "bash" if in_system_directory => ShellKind::Unknown,
        "bash" => ShellKind::Bash,
        "zsh" => ShellKind::Zsh,
        "fish" => ShellKind::Fish,
        "pwsh" | "pwsh-preview" => ShellKind::Pwsh,
        "powershell" => ShellKind::WindowsPowerShell,
        "cmd" => ShellKind::Cmd,
        _ => ShellKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_with_and_without_exe() {
        let cases = [
            (r"C:\Program Files\PowerShell\7\pwsh.exe", ShellKind::Pwsh),
            (r"C:\Program Files\PowerShell\7\pwsh", ShellKind::Pwsh),
            (r"C:\Users\x\.dotnet\tools\PWSH.EXE", ShellKind::Pwsh),
            (r"C:\Program Files\PowerShell\7-preview\pwsh-preview.exe", ShellKind::Pwsh),
            (
                r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
                ShellKind::WindowsPowerShell,
            ),
            ("PowerShell", ShellKind::WindowsPowerShell),
            (r"C:\Windows\System32\cmd.exe", ShellKind::Cmd),
            ("CMD.EXE", ShellKind::Cmd),
            ("cmd", ShellKind::Cmd),
            (r"C:\Program Files\Git\bin\bash.exe", ShellKind::Bash),
            ("C:/Program Files/Git/usr/bin/bash.exe", ShellKind::Bash),
            (r"C:\msys64\usr\bin\zsh.exe", ShellKind::Zsh),
            (r"C:\msys64\usr\bin\fish.exe", ShellKind::Fish),
            (r"C:\Windows\System32\wsl.exe", ShellKind::Unknown),
            // The WSL launcher, not bash: it must never get bash's options.
            (r"C:\Windows\System32\bash.exe", ShellKind::Unknown),
            (r"C:\WINDOWS\system32\BASH.EXE", ShellKind::Unknown),
            (r"C:\Windows\Sysnative\bash.exe", ShellKind::Unknown),
            (r"C:\Windows\SysWOW64\bash", ShellKind::Unknown),
            ("C:/Windows/System32/bash.exe", ShellKind::Unknown),
            (r"C:\Windows\System32\notepad.exe", ShellKind::Unknown),
        ];
        for (program, expected) in cases {
            assert_eq!(detect_shell(program), expected, "{program}");
        }
    }

    #[test]
    fn posix_and_wsl_paths() {
        let cases = [
            ("/bin/bash", ShellKind::Bash),
            ("/usr/local/bin/bash", ShellKind::Bash),
            ("bash", ShellKind::Bash),
            ("-bash", ShellKind::Bash),
            ("/usr/bin/zsh", ShellKind::Zsh),
            ("-zsh", ShellKind::Zsh),
            ("/opt/homebrew/bin/fish", ShellKind::Fish),
            ("/usr/bin/pwsh", ShellKind::Pwsh),
            ("/snap/bin/pwsh-preview", ShellKind::Pwsh),
            (r"\\wsl$\Ubuntu\usr\bin\zsh", ShellKind::Zsh),
            (r"\\wsl.localhost\Ubuntu-24.04\bin\bash", ShellKind::Bash),
            ("/mnt/c/Windows/System32/cmd.exe", ShellKind::Cmd),
            ("/mnt/c/Windows/System32/bash.exe", ShellKind::Unknown),
            (
                "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
                ShellKind::WindowsPowerShell,
            ),
            ("/bin/sh", ShellKind::Unknown),
            ("/bin/dash", ShellKind::Unknown),
            ("/usr/bin/bash-static", ShellKind::Unknown),
            ("/usr/bin/nu", ShellKind::Unknown),
        ];
        for (program, expected) in cases {
            assert_eq!(detect_shell(program), expected, "{program}");
        }
    }

    #[test]
    fn odd_inputs_are_unknown_and_never_panic() {
        for program in ["", "/", "\\", ".exe", "-", "bash/", r"C:\bash\", "bash.exe.exe", "bash "] {
            assert_eq!(detect_shell(program), ShellKind::Unknown, "{program:?}");
        }
    }
}
