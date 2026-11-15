//! The integration scripts, embedded from `crates/console-shell/scripts/` (spec §5.4).
//!
//! Each shell has one integration script that serves both channels: with a session nonce it
//! reports on the verified channel, without one on the open channel (ADR-008 decisions 1
//! and 6).
//!
//! Every script exists in two renderings (ADR-008 Amendment B):
//!
//! * **Injected**: what Console's launch plan starts. Only this one reads the bootstrap
//!   token, makes the session nonce and says hello. For bash and zsh that code is in the
//!   launch wrappers (the `--init-file` part, the `.zshenv` shim), which are separate files
//!   anyway because a remote install must not run them. PowerShell and fish have no wrapper:
//!   their script carries the code between two marker lines ([`INJECTED_BEGIN`],
//!   [`INJECTED_END`]).
//! * **Manual**: what a remote host or a user's own startup file loads
//!   ([`remote_install_snippet`]). It has no line that names the token, so a shell that
//!   merely inherited one cannot say hello with it.

use crate::INTEGRATION_VERSION;
use crate::detect::ShellKind;

/// Stands for [`INTEGRATION_VERSION`] in the script sources.
const VERSION_TOKEN: &str = "__CONSOLE_INTEGRATION_VERSION__";

/// The line that opens a block which only the injected rendering of a script keeps.
const INJECTED_BEGIN: &str = "# >>> injected only";

/// The line that closes such a block.
const INJECTED_END: &str = "# <<< injected only";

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

/// The manual rendering of a script: `source` without the blocks between [`INJECTED_BEGIN`]
/// and [`INJECTED_END`] (whole lines, the marker lines included).
fn without_injected(source: &str) -> String {
    let mut text = String::with_capacity(source.len());
    let mut injected = false;
    for line in source.split_inclusive('\n') {
        match line.trim() {
            INJECTED_BEGIN => injected = true,
            INJECTED_END => injected = false,
            _ if injected => {}
            _ => text.push_str(line),
        }
    }
    text
}

/// The PowerShell integration script (5.1 and 7+), as a file for a profile on a remote host:
/// the manual rendering, which never looks at the bootstrap token.
pub(crate) fn powershell() -> String {
    without_injected(&render(POWERSHELL))
}

/// The PowerShell script as inline `-Command` text: the injected rendering, with comment
/// lines and blank lines removed. The source keeps comments on lines of their own and uses
/// no here-strings, so dropping lines cannot change its meaning (checked by the hygiene
/// tests).
///
/// The text does not load the user's profiles: PowerShell has done that before it runs, so
/// what a profile started has inherited the bootstrap token. The text therefore spends the
/// token on one hello that announces a nonce made inside the shell (ADR-008 Amendment B).
/// A variant that starts PowerShell with `-NoProfile` and loads the profiles from this text
/// was written and withdrawn in WP M1-06: Microsoft Defender classified that command line
/// as malware and refused to start PowerShell (see `docs/progress/spikes/M1-06-shells.md`,
/// "Blocked"). None of its constructs may come back; a test below pins that.
pub(crate) fn powershell_bootstrap() -> String {
    let script = render(POWERSHELL);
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

/// The bash integration script, as a file a remote `~/.bashrc` sources. It is the same text
/// in both renderings: the code that reads the token is in the launch wrapper.
pub(crate) fn bash() -> String {
    render(BASH)
}

/// The file bash gets as `--init-file`: the launch wrapper, which says hello and loads the
/// user's files, followed by the integration.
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

/// The fish integration script as the vendor snippet of a local session: the injected
/// rendering.
pub(crate) fn fish() -> String {
    render(FISH)
}

/// The fish integration script as a `conf.d` snippet on a remote host: the manual rendering,
/// which never looks at the bootstrap token.
pub(crate) fn fish_manual() -> String {
    without_injected(&render(FISH))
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
/// into the running shell. It carries no nonce and no code that reads a bootstrap token:
/// blocks from such a shell are `Unverified` by construction, also when the shell inherited a
/// token from a local session it was started in (ADR-008 Amendment B, rule 4). Returns `None`
/// for [`ShellKind::Unknown`].
pub fn remote_install_snippet(shell: ShellKind) -> Option<String> {
    match shell {
        ShellKind::Bash => Some(posix_snippet("console.bash", "~/.bashrc", &bash())),
        ShellKind::Zsh => Some(posix_snippet("console.zsh", "${ZDOTDIR:-$HOME}/.zshrc", &zsh())),
        ShellKind::Fish => {
            // fish has no here-documents: the script travels as one single-quoted string, in
            // which only the backslash and the single quote need escaping.
            let quoted = fish_manual().replace('\\', "\\\\").replace('\'', "\\'");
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

    use crate::inject::{REKEY_SOURCE_ENV, TOKEN_ENV};

    /// The renderings that a launch plan starts: only they may read the bootstrap token.
    fn injected_scripts() -> Vec<(&'static str, String)> {
        let mut scripts = vec![
            ("console.ps1 (bootstrap)", powershell_bootstrap()),
            ("bash init file", bash_init_file()),
            ("console.fish (vendor snippet)", fish()),
        ];
        scripts.extend(zsh_dir());
        scripts
    }

    /// The renderings that a user's own startup file loads, on a remote host or locally.
    fn manual_scripts() -> Vec<(&'static str, String)> {
        vec![
            ("console.ps1", powershell()),
            ("console.bash", bash()),
            ("console.zsh", zsh()),
            ("console.fish (conf.d)", fish_manual()),
        ]
    }

    fn all_scripts() -> Vec<(&'static str, String)> {
        let mut scripts = injected_scripts();
        scripts.extend(manual_scripts());
        scripts
    }

    /// The lines of a script that are code: not blank, not a comment.
    fn code_lines(text: &str) -> Vec<&str> {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect()
    }

    /// ADR-008 Amendment B, rule 4: a nested or manually installed integration that finds an
    /// inherited bootstrap token gets nothing from it. The manual renderings cannot even
    /// name it: they have no line that reads the token, makes a nonce, or says the first
    /// hello.
    #[test]
    fn manual_renderings_never_touch_the_bootstrap_token() {
        let mut texts = manual_scripts();
        for shell in [ShellKind::Bash, ShellKind::Zsh, ShellKind::Fish, ShellKind::Pwsh] {
            texts.push(("remote install snippet", remote_install_snippet(shell).expect("snippet")));
        }
        for (name, text) in texts {
            // Code only: the header comments explain the token in words.
            let code = code_lines(&text).join("\n");
            for forbidden in [
                TOKEN_ENV,
                REKEY_SOURCE_ENV,
                "CONSOLE_NONCE",
                "__console_token",
                "$token",
                ";n=",
                ";H;",
                "urandom",
                "SRANDOM",
                "RandomNumberGenerator",
            ] {
                assert!(!code.contains(forbidden), "{name} contains {forbidden}");
            }
            assert!(!text.contains("# >>>") && !text.contains("# <<<"), "{name}: a marker line");
        }
        // The marker lines are balanced, so that nothing else was cut away with a block.
        for source in [POWERSHELL, FISH] {
            let begins = source.lines().filter(|line| line.trim() == INJECTED_BEGIN).count();
            let ends = source.lines().filter(|line| line.trim() == INJECTED_END).count();
            assert!(begins > 0 && begins == ends);
            let mut open = false;
            for line in source.lines() {
                match line.trim() {
                    INJECTED_BEGIN => {
                        assert!(!open, "nested block");
                        open = true;
                    }
                    INJECTED_END => {
                        assert!(open, "end without a begin");
                        open = false;
                    }
                    _ => {}
                }
            }
            assert!(!open, "a block is not closed");
        }
        for (name, source) in [("bash", BASH), ("zsh", ZSH)] {
            assert!(!source.contains("injected only"), "{name} needs no blocks: it has a wrapper");
        }
    }

    /// Every injected rendering takes the token out of the environment in its first
    /// statements, before anything else of Console's runs and before any user file.
    #[test]
    fn injected_renderings_take_the_token_out_of_the_environment_first() {
        assert_eq!(
            code_lines(&powershell_bootstrap())[..3],
            [
                "& {",
                "$token = $env:CONSOLE_BOOTSTRAP_TOKEN",
                "$env:CONSOLE_BOOTSTRAP_TOKEN = $null"
            ]
        );
        assert_eq!(
            code_lines(&bash_init_file())[..2],
            [
                "__console_token=${CONSOLE_BOOTSTRAP_TOKEN-}",
                "\\builtin unset CONSOLE_BOOTSTRAP_TOKEN"
            ]
        );
        let zshenv = zsh_dir()[0].1.clone();
        assert_eq!(
            code_lines(&zshenv)[..2],
            ["__console_token=${CONSOLE_BOOTSTRAP_TOKEN-}", "unset CONSOLE_BOOTSTRAP_TOKEN"]
        );
        assert_eq!(
            code_lines(&fish())[..4],
            [
                "set -l __console_token ''",
                "if set -q CONSOLE_BOOTSTRAP_TOKEN",
                "set __console_token $CONSOLE_BOOTSTRAP_TOKEN",
                "set -e CONSOLE_BOOTSTRAP_TOKEN",
            ]
        );
        // The hello comes before the first user file is loaded (bash, zsh), and in every
        // script before a hook is installed.
        let before = |text: &str, first: &str, second: &str| {
            let a = text.find(first).unwrap_or_else(|| panic!("no {first:?}"));
            let b = text.find(second).unwrap_or_else(|| panic!("no {second:?}"));
            assert!(a < b, "{first:?} must come before {second:?}");
        };
        before(&bash_init_file(), ";H;bash;", "\\builtin source ");
        before(&bash_init_file(), ";H;bash;", "__console_install\n");
        before(&zshenv, ";H;zsh;", "source \"${ZDOTDIR:-$HOME}/.zshenv\"");
        before(&fish(), ";H;fish;", "--on-event");
        before(&powershell_bootstrap(), "';H;'", "function global:");
        before(&powershell_bootstrap(), "';H;'", "$global:__ConsoleShell = $s");
    }

    /// The session nonce comes from a cryptographic source or not at all: PowerShell's
    /// `RandomNumberGenerator`, bash's `SRANDOM` (5.1 and later), `/dev/urandom` elsewhere.
    /// Nothing in any script reads `RANDOM`, fish's `random`, `Get-Random`, `System.Random`
    /// or the clock.
    #[test]
    fn the_nonce_comes_from_a_cryptographic_source_only() {
        assert!(
            powershell_bootstrap()
                .contains("[System.Security.Cryptography.RandomNumberGenerator]::Create()")
        );
        assert!(bash_init_file().contains("$SRANDOM") && bash_init_file().contains("/dev/urandom"));
        assert!(zsh_dir()[0].1.contains("</dev/urandom"));
        assert!(fish().contains("/dev/urandom"));
        for (name, text) in all_scripts() {
            for (number, line) in code_lines(&text).iter().enumerate() {
                let lower = line.to_ascii_lowercase();
                // The word is fine only in the names of the three sources and of the
                // functions that read them.
                let mut rest = lower.clone();
                for known in ["randomnumbergenerator", "srandom", "urandom", "__console_random"] {
                    rest = rest.replace(known, "");
                }
                assert!(
                    !rest.contains("random"),
                    "{name}, code line {}: a weak random source: {line}",
                    number + 1
                );
                for clock in ["epoch", "get-date", "datetime", "seconds", "$(date", "(date ", "%n"]
                {
                    assert!(!lower.contains(clock), "{name}: {clock} in: {line}");
                }
            }
        }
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
        // The hello of every injected rendering names the version, the level and the nonce.
        assert!(
            powershell_bootstrap().contains(&format!(
                "+ $PID + ';{INTEGRATION_VERSION};' + $level + ';n=' + $fresh +"
            ))
        );
        assert!(
            bash_init_file().contains(&format!("]7711;%s;H;bash;%s;{INTEGRATION_VERSION};%s;n=%s"))
        );
        assert!(bash().contains(&format!("\"H;bash;$$;{INTEGRATION_VERSION};$__console_level\"")));
        assert!(
            zsh_dir()[0].1.contains(&format!(";H;zsh;$$;{INTEGRATION_VERSION};full;n=$REPLY\""))
        );
        assert!(fish().contains(&format!("]7711;%s;H;fish;%s;{INTEGRATION_VERSION};%s;n=%s")));
    }

    /// A script that cannot make a nonce spends the token on a hello without one: the same
    /// fields, the level `none`, and no `n=`. `SessionAuth` answers it with
    /// `Poisoned(InvalidHello)` (tested there), so the token is dead for whoever inherited it.
    #[test]
    fn every_injected_rendering_spends_the_token_when_it_cannot_rekey() {
        let v = INTEGRATION_VERSION;
        assert!(powershell_bootstrap().contains(&format!("+ $PID + ';{v};none' + $esc + '\\')")));
        assert!(bash_init_file().contains(&format!("]7711;%s;H;bash;%s;{v};none\\033")));
        assert!(zsh_dir()[0].1.contains(&format!("$__console_token;H;zsh;$$;{v};none\"")));
        assert!(fish().contains(&format!("]7711;%s;H;fish;%s;{v};none\\e")));
        // fish looks for `od` in its usual places before it trusts PATH.
        let fish = fish();
        let absolute = fish.find("/usr/bin/od /bin/od").expect("absolute candidates");
        let path = fish.find("command -s od").expect("PATH as the fallback");
        assert!(absolute < path);
    }

    /// The marker lines select whole blocks: the manual rendering is the source without
    /// them, and the injected one is the source as it is.
    #[test]
    fn without_injected_removes_whole_blocks_and_nothing_else() {
        let source = "a\n  # >>> injected only\n  secret\n  # <<< injected only\nb\n# >>> injected only\nc\n# <<< injected only\nd\n";
        assert_eq!(without_injected(source), "a\nb\nd\n");
        assert_eq!(without_injected("a\nb\n"), "a\nb\n");
        // A marker inside a line is text, not a marker.
        assert_eq!(without_injected("x # >>> injected only\ny\n"), "x # >>> injected only\ny\n");
        assert!(fish().len() > fish_manual().len() && powershell_bootstrap().contains("$token"));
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
        }
        // The injected renderings carry both channels as well, and name the token variable.
        for (name, text) in [
            ("ps1 bootstrap", powershell_bootstrap()),
            ("bash init file", bash_init_file()),
            ("fish vendor snippet", fish()),
        ] {
            assert!(text.contains("]7711;") && text.contains("133;A;aid="), "{name}");
            assert!(text.contains(TOKEN_ENV), "{name}: takes the token from the environment");
        }
        assert!(zsh_dir()[0].1.contains(TOKEN_ENV), "the .zshenv shim takes the token");
    }

    /// Spec §5.5 item 4 (Spike A finding 2): both renderings of the PowerShell script wrap
    /// `Clear-Host`. The wrapper keeps the function that was there before (PowerShell's own or
    /// the user's), runs it first, and then writes cursor home, ED 2 and ED 3. It is defined
    /// once, after the hooks, in the part both renderings share, and nothing else in the
    /// script writes a clear. The live test is `clear_host_reaches_the_terminal_as_a_clear`.
    #[test]
    fn powershell_wraps_clear_host_and_keeps_the_previous_one() {
        for (name, text) in [("manual", powershell()), ("bootstrap", powershell_bootstrap())] {
            let code = code_lines(&text);
            let saved = "$clear = Get-Item -LiteralPath function:Clear-Host -ErrorAction Ignore";
            let at = |line: &str| {
                code.iter()
                    .position(|code| *code == line)
                    .unwrap_or_else(|| panic!("{name}: no line {line:?}"))
            };
            let order = [
                at("& $s.Hook"),
                at(saved),
                at("if ($clear) { $s.ClearHost = $clear.ScriptBlock }"),
                at("function global:Clear-Host {"),
                at("if ($st.ClearHost) { & $st.ClearHost @args }"),
                at("[Console]::Write($e + '[H' + $e + '[2J' + $e + '[3J')"),
                at("function global:prompt {"),
            ];
            assert!(order.is_sorted() && order[3] + 4 == order[5], "{name}: {order:?}");
            assert_eq!(code[order[5] - 1], "$e = [string][char]27", "{name}");
            assert_eq!(text.matches("function global:Clear-Host").count(), 1, "{name}");
            assert_eq!(text.matches("[2J").count(), 1, "{name}");
            assert_eq!(text.matches("[3J").count(), 1, "{name}");
        }
        // The previous Clear-Host is kept in the state table, not in a variable of its own.
        assert!(powershell().contains("ClearHost  = $null"));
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
        assert_eq!(plain, fish_manual());
    }
}
