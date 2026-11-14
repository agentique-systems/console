//! The integration scripts, embedded from `crates/console-shell/scripts/` (spec §5.4).
//!
//! Each shell has one integration script that serves both channels: with a nonce it reports
//! on the verified channel, without one on the open channel (ADR-008 decisions 1 and 6).
//! Launch wrappers (the bash `--init-file` part, the zsh `ZDOTDIR` shims) are separate
//! files, because a remote install must not run them.

use crate::INTEGRATION_VERSION;
use crate::detect::ShellKind;

/// Stands for [`INTEGRATION_VERSION`] in the script sources.
const VERSION_TOKEN: &str = "__CONSOLE_INTEGRATION_VERSION__";

const POWERSHELL: &str = include_str!("../scripts/console.ps1");
const BASH: &str = include_str!("../scripts/console.bash");
const BASH_INIT: &str = include_str!("../scripts/bash-init.bash");
const ZSH: &str = include_str!("../scripts/console.zsh");
const ZSH_ENV: &str = include_str!("../scripts/zsh-env.zsh");
const ZSH_PROFILE: &str = include_str!("../scripts/zsh-profile.zsh");
const ZSH_RC: &str = include_str!("../scripts/zsh-rc.zsh");
const ZSH_LOGIN: &str = include_str!("../scripts/zsh-login.zsh");
const FISH: &str = include_str!("../scripts/console.fish");
const CMD_INIT: &str = include_str!("../scripts/console-init.cmd");

/// The `PROMPT` value that makes `cmd.exe` emit open-channel markers (spec §5.4 table,
/// ADR-008 decision 7, ADR-021 decision 2). At every prompt cmd then writes, in this order:
///
/// ```text
/// ESC ] 133 ; D ; aid=cmd ST                  the previous command ended (no exit code)
/// ESC ] 133 ; A ; aid=cmd ST                  prompt start
/// ESC ] 9 ; 9 ; <current directory> ST        working directory
/// <current directory>>                        the usual `$P$G` prompt text
/// ESC ] 133 ; B ; aid=cmd ; level=prompt ST   input start of a prompt-level context
/// ```
///
/// (written here with spaces for reading; the sequences contain none, and `ST` is `ESC \`).
/// `aid=cmd` is the same in every marker, so the return to cmd after a nested shell is exact:
/// a nested shell reports its process id as `aid`. `level=prompt` declares that no
/// output-start marker (`C`) will ever follow; the session controller maps it to
/// `InputStart { prompt_level: true }`. cmd cannot report an exit code or a command line.
/// `$Q` is cmd's prompt code for `=`.
pub const CMD_PROMPT: &str =
    r"$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$P$G$e]133;B;aid$Qcmd;level$Qprompt$e\";

fn render(source: &str) -> String {
    source.replace(VERSION_TOKEN, INTEGRATION_VERSION)
}

/// The PowerShell integration script (5.1 and 7+), as a file for a remote profile.
pub(crate) fn powershell() -> String {
    render(POWERSHELL)
}

/// The PowerShell script as inline `-Command` text: comment lines and blank lines removed.
/// The source keeps comments on lines of their own and uses no here-strings, so dropping
/// lines cannot change its meaning (checked by the hygiene tests).
///
/// The text does not load the user's profiles: PowerShell has done that before it runs.
/// A variant that starts PowerShell with `-NoProfile` and loads the profiles from this text,
/// after the nonce has left the environment, was written and withdrawn in WP M1-06: Microsoft
/// Defender classified that command line as malware and refused to start PowerShell (see
/// `docs/progress/spikes/M1-06-shells.md`, "Blocked").
pub(crate) fn powershell_bootstrap() -> String {
    let script = powershell();
    let mut text = String::with_capacity(script.len());
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

/// The bash integration script, as a file a remote `~/.bashrc` sources.
pub(crate) fn bash() -> String {
    render(BASH)
}

/// The file bash gets as `--init-file`: the launch wrapper followed by the integration.
pub(crate) fn bash_init_file() -> String {
    let mut text = render(BASH_INIT);
    text.push_str(&bash());
    text
}

/// The zsh integration script, as a file a remote `~/.zshrc` sources.
pub(crate) fn zsh() -> String {
    render(ZSH)
}

/// The contents of the wrapper `ZDOTDIR`: file name and text.
pub(crate) fn zsh_dir() -> [(&'static str, String); 5] {
    [
        (".zshenv", render(ZSH_ENV)),
        (".zprofile", render(ZSH_PROFILE)),
        (".zshrc", render(ZSH_RC)),
        (".zlogin", render(ZSH_LOGIN)),
        ("console.zsh", zsh()),
    ]
}

/// The fish integration script (vendor snippet locally, `conf.d` snippet remotely).
pub(crate) fn fish() -> String {
    render(FISH)
}

/// The batch file `cmd.exe` runs at start (`/K`): it switches the console to code page 65001
/// (spec §6.6) and prints nothing. Batch files use CR LF, whatever the checkout did.
pub(crate) fn cmd_init_file() -> String {
    CMD_INIT.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Text the user can paste into a shell on a remote host to install the open-channel variant
/// of the integration there (spec §5.4 "Remote shells", ADR-008 decision 6).
///
/// The snippet writes the script below `~/.config` (for PowerShell, `$HOME/.config/console`),
/// adds one line to the shell's startup file unless it is already there, and loads the script
/// into the running shell. It carries no nonce: blocks from such a shell are `Unverified` by
/// construction. Returns `None` for [`ShellKind::Unknown`].
pub fn remote_install_snippet(shell: ShellKind) -> Option<String> {
    match shell {
        ShellKind::Bash => Some(posix_snippet("console.bash", "~/.bashrc", &bash())),
        ShellKind::Zsh => Some(posix_snippet("console.zsh", "${ZDOTDIR:-$HOME}/.zshrc", &zsh())),
        ShellKind::Fish => {
            // fish has no here-documents: the script travels as one single-quoted string, in
            // which only the backslash and the single quote need escaping.
            let quoted = fish().replace('\\', "\\\\").replace('\'', "\\'");
            Some(format!(
                "mkdir -p ~/.config/fish/conf.d\n\
                 and printf '%s' '{quoted}' > ~/.config/fish/conf.d/console.fish\n\
                 and source ~/.config/fish/conf.d/console.fish\n"
            ))
        }
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => Some(format!(
            "$consoleDir = Join-Path $HOME '.config/console'\n\
             $null = New-Item -ItemType Directory -Force -Path $consoleDir, (Split-Path -Parent $PROFILE)\n\
             $consoleFile = Join-Path $consoleDir 'console.ps1'\n\
             Set-Content -LiteralPath $consoleFile -Encoding UTF8 -Value @'\n\
             {script}'@\n\
             if (-not (Test-Path -LiteralPath $PROFILE) -or -not (Select-String -LiteralPath $PROFILE -SimpleMatch 'console.ps1' -Quiet)) {{\n\
             \x20   Add-Content -LiteralPath $PROFILE -Value ('. ''' + $consoleFile.Replace('''', '''''') + '''')\n\
             }}\n\
             . $consoleFile\n",
            script = powershell()
        )),
        ShellKind::Cmd => Some(format!("prompt {CMD_PROMPT}\n")),
        ShellKind::Unknown => None,
    }
}

/// End marker of the here-document in the POSIX snippets. No script may contain it.
const HEREDOC_END: &str = "CONSOLE_INTEGRATION_EOF";

fn posix_snippet(file: &str, rc: &str, script: &str) -> String {
    format!(
        "mkdir -p ~/.config/console && cat > ~/.config/console/{file} <<'{HEREDOC_END}'\n\
         {script}{HEREDOC_END}\n\
         grep -qs 'console/{file}' {rc} || printf '\\n[ -r ~/.config/console/{file} ] && . ~/.config/console/{file}\\n' >> {rc}\n\
         . ~/.config/console/{file}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_scripts() -> Vec<(&'static str, String)> {
        let mut scripts = vec![
            ("console.ps1", powershell()),
            ("console.ps1 (bootstrap)", powershell_bootstrap()),
            ("console.bash", bash()),
            ("bash init file", bash_init_file()),
            ("console.fish", fish()),
        ];
        scripts.extend(zsh_dir());
        scripts
    }

    /// Spec §5.4: LF for POSIX shells (and nothing here needs CR LF).
    #[test]
    fn no_script_contains_a_carriage_return() {
        for (name, text) in all_scripts() {
            assert!(!text.contains('\r'), "{name} contains CR");
            assert!(text.ends_with('\n'), "{name} must end with a line feed");
        }
    }

    /// The batch file for cmd: one command that prints nothing, with the CR LF that batch
    /// files use, whatever line endings the checkout produced.
    #[test]
    fn cmd_init_file_switches_the_code_page_and_nothing_else() {
        assert_eq!(cmd_init_file(), "@chcp 65001>nul\r\n");
    }

    #[test]
    fn scripts_are_ascii() {
        // Stricter than "UTF-8 for PowerShell": pure ASCII reads the same in every code page,
        // so Windows PowerShell 5.1 cannot misread a remote copy saved without a BOM.
        for (name, text) in all_scripts() {
            assert!(text.is_ascii(), "{name} contains non-ASCII characters");
        }
    }

    #[test]
    fn the_version_is_filled_in() {
        for (name, text) in all_scripts() {
            assert!(!text.contains(VERSION_TOKEN), "{name} still has the version token");
        }
        assert!(powershell().contains(&format!("Version    = '{INTEGRATION_VERSION}'")));
        assert!(bash().contains(&format!("\"H;bash;$$;{INTEGRATION_VERSION};")));
        assert!(zsh().contains(&format!("\"H;zsh;$$;{INTEGRATION_VERSION};")));
        assert!(fish().contains(&format!("\"H;fish;$fish_pid;{INTEGRATION_VERSION};")));
    }

    /// No script may contain anything that looks like a nonce: the nonce reaches a shell
    /// through the environment only (ADR-008 decision 4).
    #[test]
    fn no_script_contains_a_literal_nonce() {
        for (name, text) in all_scripts() {
            let mut run = 0;
            for c in text.chars() {
                run = if c.is_ascii_hexdigit() { run + 1 } else { 0 };
                assert!(run < 32, "{name} contains 32 hex digits in a row");
            }
        }
    }

    /// The bootstrap travels as one command-line argument (spec §5.4: "passed as a command
    /// argument rather than as a script file").
    #[test]
    fn powershell_bootstrap_is_fit_for_a_command_line() {
        let text = powershell_bootstrap();
        assert!(!text.contains('"'), "a double quote would need escaping on a command line");
        assert!(!text.contains("@'"), "no here-strings");
        assert!(!text.lines().any(|line| line.trim_start().starts_with('#')));
        assert!(!text.contains("<#"), "no block comments");
        // CreateProcessW allows 32,767 characters for the whole command line.
        assert!(text.len() < 12_000, "bootstrap is {} bytes", text.len());
        // Nothing in it touches the execution policy or writes a file.
        let lower = text.to_ascii_lowercase();
        for forbidden in ["executionpolicy", "bypass", "set-content", "out-file", "add-content"] {
            assert!(!lower.contains(forbidden), "bootstrap mentions {forbidden}");
        }
        // The withdrawn family (WP M1-06, `docs/progress/spikes/M1-06-shells.md` §0): a text
        // that loads the profiles itself was classified as malware by Microsoft Defender,
        // which then refused to start PowerShell. None of its constructs may come back
        // without the decision that section asks for: no profile loading, no nested
        // pipeline, no history clearing, no `-NoProfile` of Console's own.
        for withdrawn in ["$profile", "[powershell]", "addscript", "clear-history", "-noprofile"] {
            assert!(!lower.contains(withdrawn), "bootstrap contains {withdrawn}: see spike §0");
        }
    }

    /// The nonce leaves the environment in the first statements of the text, before anything
    /// else of Console's runs.
    #[test]
    fn powershell_bootstrap_takes_the_nonce_first() {
        let text = powershell_bootstrap();
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        assert_eq!(
            lines[..3],
            ["& {", "$nonce = $env:CONSOLE_NONCE", "$env:CONSOLE_NONCE = $null"]
        );
    }

    /// Removing comment lines must not remove code. That holds when no string spans lines:
    /// every code line then has an even number of quote characters.
    #[test]
    fn powershell_source_has_no_multi_line_strings() {
        for (number, line) in powershell_bootstrap().lines().enumerate() {
            let quotes = line.matches('\'').count();
            assert!(quotes % 2 == 0, "line {}: unbalanced quotes: {line}", number + 1);
        }
    }

    #[test]
    fn scripts_emit_the_verified_channel_and_the_open_channel() {
        for (name, text) in
            [("ps1", powershell()), ("bash", bash()), ("zsh", zsh()), ("fish", fish())]
        {
            assert!(text.contains("]7711;"), "{name}: verified channel");
            assert!(text.contains("133;A;aid="), "{name}: open channel prompt start with aid");
            assert!(text.contains("133;C;aid="), "{name}: open channel output start with aid");
            assert!(text.contains("133;D;"), "{name}: open channel command end");
            assert!(text.contains("7;file://"), "{name}: OSC 7");
            assert!(text.contains("CONSOLE_NONCE"), "{name}: takes the nonce from the environment");
        }
    }

    #[test]
    fn cmd_prompt_is_the_documented_string() {
        assert_eq!(
            CMD_PROMPT,
            "$e]133;D;aid$Qcmd$e\\$e]133;A;aid$Qcmd$e\\$e]9;9;$P$e\\$P$G$e]133;B;aid$Qcmd;level$Qprompt$e\\"
        );
        // `$P$G` is what cmd shows without a PROMPT variable; the plan swaps it for the
        // user's own prompt text.
        assert_eq!(CMD_PROMPT.matches("$P$G$e]133;B").count(), 1);
        assert!(!CMD_PROMPT.contains("7711"), "cmd reports on the open channel only");
    }

    #[test]
    fn remote_snippets_exist_for_every_known_shell() {
        for shell in [
            ShellKind::Bash,
            ShellKind::Zsh,
            ShellKind::Fish,
            ShellKind::Pwsh,
            ShellKind::WindowsPowerShell,
            ShellKind::Cmd,
        ] {
            let snippet = remote_install_snippet(shell).expect("snippet");
            assert!(!snippet.contains('\r'), "{shell:?}");
            assert!(snippet.ends_with('\n'), "{shell:?}");
            assert!(snippet.contains("133;"), "{shell:?}: the open channel");
        }
        assert_eq!(remote_install_snippet(ShellKind::Unknown), None);
        assert_eq!(
            remote_install_snippet(ShellKind::Pwsh),
            remote_install_snippet(ShellKind::WindowsPowerShell)
        );
    }

    #[test]
    fn posix_snippets_wrap_the_script_in_a_quoted_here_document() {
        for (shell, script) in [(ShellKind::Bash, bash()), (ShellKind::Zsh, zsh())] {
            assert!(!script.contains(HEREDOC_END), "{shell:?}: script contains the end marker");
            let snippet = remote_install_snippet(shell).expect("snippet");
            let body = format!("<<'{HEREDOC_END}'\n{script}{HEREDOC_END}\n");
            assert!(snippet.contains(&body), "{shell:?}: the script is embedded verbatim");
        }
    }

    #[test]
    fn powershell_snippet_wraps_the_script_in_a_literal_here_string() {
        let script = powershell();
        assert!(
            !script.lines().any(|line| line.starts_with("'@")),
            "a line starting with '@ would end the here-string early"
        );
        let snippet = remote_install_snippet(ShellKind::Pwsh).expect("snippet");
        assert!(snippet.contains(&format!("@'\n{script}'@\n")));
    }

    #[test]
    fn fish_snippet_quotes_the_script() {
        let snippet = remote_install_snippet(ShellKind::Fish).expect("snippet");
        let start = snippet.find("printf '%s' '").expect("printf") + "printf '%s' '".len();
        let end = snippet.rfind("' > ~/.config/fish/conf.d/console.fish").expect("redirect");
        let quoted = &snippet[start..end];
        // Undo fish's single-quote escaping; the result must be the script.
        let mut plain = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                plain.push(chars.next().expect("escape"));
            } else {
                assert_ne!(c, '\'', "an unescaped quote would end the string");
                plain.push(c);
            }
        }
        assert_eq!(plain, fish());
    }
}
