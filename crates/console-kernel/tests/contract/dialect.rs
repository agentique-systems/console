//! The same contract in each shell's own words: the command texts the suite submits.
//! Arguments are plain words (letters, digits, `-`, `_`, `.`, spaces) unless stated.

use std::path::Path;

use console_kernel::ShellKind;

use crate::harness::{powershell_profile, windows};

/// The commands of one shell.
#[derive(Debug, Clone, Copy)]
pub struct Dialect(pub ShellKind);

impl Dialect {
    fn powershell(self) -> bool {
        matches!(self.0, ShellKind::Pwsh | ShellKind::WindowsPowerShell)
    }

    /// Prints `text` and a line feed.
    pub fn echo(self, text: &str) -> String {
        if self.powershell() { format!("Write-Output '{text}'") } else { format!("echo '{text}'") }
    }

    /// Sets the shell variable `name` (a valid name in every shell).
    pub fn set_var(self, name: &str, value: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => format!("${name} = '{value}'"),
            ShellKind::Fish => format!("set -g {name} '{value}'"),
            _ => format!("{name}='{value}'"),
        }
    }

    /// Prints the shell variable `name`, or `unset`.
    pub fn print_var(self, name: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                format!("if ($null -eq ${name}) {{ 'unset' }} else {{ 'value=' + ${name} }}")
            }
            ShellKind::Fish => {
                format!("if set -q {name}; echo value=${name}; else; echo unset; end")
            }
            _ => format!("echo \"${{{name}+value=${name}}}${{{name}-unset}}\""),
        }
    }

    /// Defines a function `name` that prints `text`.
    pub fn define_function(self, name: &str, text: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                format!("function {name} {{ Write-Output '{text}' }}")
            }
            ShellKind::Fish => format!("function {name}; echo '{text}'; end"),
            _ => format!("{name}() {{ echo '{text}'; }}"),
        }
    }

    /// Defines an alias `name` for a command that prints `text`.
    pub fn define_alias(self, name: &str, text: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                format!(
                    "function ck-alias-target {{ Write-Output '{text}' }}; Set-Alias {name} ck-alias-target"
                )
            }
            ShellKind::Fish => format!("alias {name} \"echo '{text}'\""),
            _ => format!("alias {name}=\"echo '{text}'\""),
        }
    }

    /// Changes to the directory `dir` (relative, may contain any printable character but `'`).
    pub fn cd(self, dir: &str) -> String {
        if self.powershell() {
            format!("Set-Location -LiteralPath '{dir}'")
        } else {
            format!("cd '{dir}'")
        }
    }

    /// Prints the working directory.
    pub fn print_cwd(self) -> String {
        if self.powershell() { "(Get-Location).Path".into() } else { "pwd".into() }
    }

    /// Sets the environment variable `name`.
    pub fn set_env(self, name: &str, value: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => format!("$env:{name} = '{value}'"),
            ShellKind::Fish => format!("set -gx {name} '{value}'"),
            _ => format!("export {name}='{value}'"),
        }
    }

    /// Prints the environment variable `name` as a child process sees it.
    pub fn print_env_in_child(self, name: &str) -> String {
        if windows() && self.powershell() {
            format!("cmd.exe /d /c echo env=%{name}%")
        } else {
            format!("sh -c 'echo env=${name}'")
        }
    }

    /// A program (not a builtin) that exits with `code`.
    pub fn native_exit(self, code: i32) -> String {
        if windows() {
            if self.powershell() {
                format!("cmd.exe /d /c exit {code}")
            } else {
                format!("cmd //d //c exit {code}")
            }
        } else {
            format!("sh -c 'exit {code}'")
        }
    }

    /// A command of the shell itself that fails, and the status the shell reports for it.
    pub fn failing_builtin(self) -> (String, i32) {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                ("Get-Item -LiteralPath 'ck-does-not-exist'".into(), 1)
            }
            _ => ("false".into(), 1),
        }
    }

    /// Sleeps `seconds` in the shell's own way.
    pub fn sleep(self, seconds: u32) -> String {
        if self.powershell() {
            format!("Start-Sleep -Seconds {seconds}")
        } else {
            format!("sleep {seconds}")
        }
    }

    /// A program (not a builtin) that runs for about `seconds`.
    pub fn native_wait(self, seconds: u32) -> String {
        if windows() {
            format!("ping -n {} 127.0.0.1", seconds + 1)
        } else {
            format!("sleep {seconds}")
        }
    }

    /// Starts a program in the background that prints `text` after about a second, and
    /// returns at once.
    pub fn background_print(self, text: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell if windows() => format!(
                "Start-Process -NoNewWindow -FilePath cmd.exe -ArgumentList '/d','/c','ping -n 2 127.0.0.1 >nul & echo {text}'"
            ),
            // .NET joins the argument list with spaces and splits it again: one quoted string.
            ShellKind::Pwsh => format!(
                "Start-Process -NoNewWindow -FilePath sh -ArgumentList '-c \"sleep 1; echo {text}\"'"
            ),
            ShellKind::Fish => format!("fish -c 'sleep 1; echo {text}' &"),
            _ => format!("(sleep 1; echo '{text}') &"),
        }
    }

    /// Starts a program in the background that runs for about `seconds`.
    pub fn background_wait(self, seconds: u32) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell if windows() => format!(
                "Start-Process -NoNewWindow -FilePath ping.exe -ArgumentList '-n','{}','127.0.0.1'",
                seconds + 1
            ),
            ShellKind::Pwsh => {
                format!("Start-Process -NoNewWindow -FilePath sleep -ArgumentList '{seconds}'")
            }
            // Not a job of the shell: zsh and fish refuse a first `exit` while jobs run (as at
            // a prompt), and the program is meant to outlive the shell.
            ShellKind::Zsh => format!("sleep {seconds} >/dev/null &!"),
            ShellKind::Fish => format!("sleep {seconds} >/dev/null & disown"),
            _ => format!("sleep {seconds} >/dev/null &"),
        }
    }

    /// Ends the shell with `code`.
    pub fn exit(self, code: i32) -> String {
        format!("exit {code}")
    }

    /// Prints the shell's environment and that of a child process, one variable per line.
    pub fn environment_dump(self) -> String {
        let child = if windows() { "cmd.exe /d /c set" } else { "env" };
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => format!(
                "Get-ChildItem env: | ForEach-Object {{ $_.Name + '=' + $_.Value }}; {child}"
            ),
            _ => {
                if windows() {
                    "env; cmd //d //c set".into()
                } else {
                    "env; env".into()
                }
            }
        }
    }

    /// Writes an OSC 7711 with the given payload to the terminal, then prints `after`.
    pub fn write_osc(self, payload: &str, after: &str) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => format!(
                "[Console]::Write([char]27 + ']7711;{payload}' + [char]27 + '\\'); Write-Output '{after}'"
            ),
            _ => format!("printf '\\033]7711;{payload}\\033\\\\'; echo '{after}'"),
        }
    }

    /// Two lines: a variable on the first, used on the second; prints 42.
    pub fn multi_line(self) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                "$ckA = 20\nif ($true) {\n  Write-Output ('sum=' + ($ckA + 22))\n}".into()
            }
            ShellKind::Fish => "set ck_a 20\nif true\n  echo sum=(math $ck_a + 22)\nend".into(),
            _ => "ck_a=20\nif true; then\n  echo \"sum=$((ck_a + 22))\"\nfi".into(),
        }
    }

    /// Prints the last `n` entries of the shell's own history, oldest first.
    pub fn history_tail(self, n: usize) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                format!("Get-History -Count {n} | ForEach-Object {{ 'engine:' + $_.CommandLine }}")
            }
            ShellKind::Fish => format!("history --max {n}"),
            // zsh's `history N` lists from event N on; `-N` lists the last N.
            ShellKind::Zsh => format!("history -{}", n + 1),
            _ => format!("history {}", n + 1),
        }
    }

    /// Defines a completion of the shell's own system for the command `ck-cmd` that offers
    /// `ck-alpha` and `ck-beta`, where the shell has one this suite can define.
    pub fn define_completion(self) -> Option<String> {
        match self.0 {
            ShellKind::Bash => Some(
                "ck_complete() { COMPREPLY=(ck-alpha ck-beta); }; complete -F ck_complete ck-cmd"
                    .into(),
            ),
            ShellKind::Fish => Some("complete -c ck-cmd -f -a 'ck-alpha ck-beta'".into()),
            // compsys's way; compinit has run (the user's, or the kernel's at the first
            // request).
            ShellKind::Zsh => Some(
                "_ck_complete() { compadd ck-alpha ck-beta }; compdef _ck_complete ck-cmd".into(),
            ),
            _ => None,
        }
    }

    /// Text the shell's parser finds incomplete (an open block); it would print
    /// `ck-incomplete` if it ran.
    pub fn incomplete_text(self) -> String {
        match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
                "foreach ($x in 1..2) { Write-Output ('ck-incomplete-' + $x)".into()
            }
            ShellKind::Fish => "begin; echo ck-incomplete".into(),
            _ => "if true; then echo ck-incomplete".into(),
        }
    }

    /// Sleeps `ms` milliseconds.
    pub fn sleep_ms(self, ms: u32) -> String {
        if self.powershell() {
            format!("Start-Sleep -Milliseconds {ms}")
        } else {
            format!("sleep {}.{:03}", ms / 1000, ms % 1000)
        }
    }

    /// Turns on the shell's "export every assignment" option, where it has one.
    pub fn allexport_on(self) -> Option<&'static str> {
        match self.0 {
            ShellKind::Bash => Some("set -a"),
            ShellKind::Zsh => Some("setopt allexport"),
            _ => None,
        }
    }

    /// A command that prints the SHA-256 (hex) of `payload` followed by a line feed, with the
    /// payload given literally in the command text (POSIX shells), so that the hash proves the
    /// text arrived byte for byte.
    pub fn hash_of_literal(self, payload: &str) -> String {
        let hash = "{ sha256sum 2>/dev/null || shasum -a 256; }";
        match self.0 {
            ShellKind::Fish => {
                let quoted = payload.replace('\\', "\\\\").replace('\'', "\\'");
                format!(
                    "printf '%s\\n' '{quoted}' | begin; sha256sum 2>/dev/null; or shasum -a 256; end"
                )
            }
            _ => format!("{hash} <<'CKEOF'\n{payload}\nCKEOF"),
        }
    }

    /// A command name prefix and a full name it completes to.
    pub fn command_prefix(self) -> (&'static str, &'static str) {
        if self.powershell() { ("Get-ChildIt", "Get-ChildItem") } else { ("ech", "echo") }
    }

    /// The startup file of a hermetic home and what it must contain: it prints
    /// `ck-startup-output`, defines the function `ck-greet` that prints `ck-greeting`, and sets
    /// a prompt containing `CKPROMPT`.
    pub fn write_startup_file(self, home: &Path) {
        let (path, text) = match self.0 {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => (
                powershell_profile(self.0, home),
                "Write-Output 'ck-startup-output'\nfunction ck-greet { Write-Output 'ck-greeting' }\nfunction prompt { 'CKPROMPT> ' }\n",
            ),
            ShellKind::Bash => (
                home.join(".bashrc"),
                "echo ck-startup-output\nck-greet() { echo ck-greeting; }\nPS1='CKPROMPT$ '\n",
            ),
            ShellKind::Zsh => (
                home.join(".zshrc"),
                "echo ck-startup-output\nck-greet() { echo ck-greeting; }\nPS1='CKPROMPT%# '\n",
            ),
            ShellKind::Fish => {
                // The prompt as most fish users have it: an autoloaded function file.
                let functions = home.join(".config/fish/functions");
                std::fs::create_dir_all(&functions).expect("dir");
                std::fs::write(
                    functions.join("fish_prompt.fish"),
                    "function fish_prompt\n    echo -n 'CKPROMPT> '\nend\n",
                )
                .expect("prompt file");
                (
                    home.join(".config/fish/config.fish"),
                    "echo ck-startup-output\nfunction ck-greet; echo ck-greeting; end\n",
                )
            }
            ShellKind::Cmd => unreachable!("the contract suite runs Full-level kernels only"),
        };
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("startup file");
    }
}
