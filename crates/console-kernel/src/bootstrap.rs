//! Bootstrap plans (spec §4.4 table "Expected starting points", §14.1 `console-kernel`:
//! "integration scripts per shell, kernel channel messages, bootstrap plans").
//!
//! A plan says exactly how to start a shell with its integration: the program, the arguments,
//! the complete environment, and the files to write into a Console-owned integration
//! directory first (never a user file). Starting the process, creating the channel, and
//! writing the files are the session host's work; this module computes and does no I/O.
//!
//! **Full level** (spec §4.3, §4.4): the kernel loop and its channel.
//!
//! | Shell | Started as | Files |
//! |---|---|---|
//! | PowerShell 7, Windows PowerShell 5.1 | `… -NoLogo -NoExit -Command <kernel.ps1 as inline text>` | none (an inline text runs under every execution policy, a script file does not) |
//! | bash (not on a Windows host) | `bash --rcfile <dir>/kernel.bash -i` | `kernel.bash` |
//! | zsh (not on a Windows host) | `zsh -i`, with `ZDOTDIR=<dir>/zsh` | `zsh/.zshenv`, `zsh/.zprofile`, `zsh/.zshrc`, `zsh/.zlogin` |
//! | fish (not on a Windows host; not adopted, see below) | `fish -i`, with `<dir>/fish-data` first on `XDG_DATA_DIRS` | `fish-data/fish/vendor_conf.d/console-kernel.fish` |
//!
//! fish's Full-level kernel is not adopted: it cannot keep the channel from every program fish
//! starts (command substitutions and the handlers fish calls itself inherit its descriptors;
//! K.md "M3-05", spec §13.6). [`plan`] gives fish the Prompt-level integration below, also to a
//! launch that asks for Full level; only [`plan_with_unadopted_kernels`] plans the kernel, for
//! the contract suite and K.md's probes.
//!
//! Every Full-level shell also gets `CONSOLE_KERNEL_CHANNEL=<from host>,<to host>`: the
//! numbers of the two inherited pipe ends (spec §4.3: "Its handle number may appear in the
//! environment; nothing secret does"). The integration takes it out of the environment before
//! anything else.
//!
//! **Prompt level** (spec §4.2, ADR-102): no channel; the shell's prompt writes the prompt
//! markers of [`crate::marker`], and the session host types each run into the terminal.
//!
//! | Shell | Started as | Files |
//! |---|---|---|
//! | cmd.exe | `cmd.exe [kept switches] /k <SystemRoot>\System32\chcp.com 65001` (the UTF-8 code page, spec §5.8 item 4: Console's own text, no file), with `PROMPT` = the markers around the user's `PROMPT` (default `$P$G`) | none |
//! | bash on a Windows host (Git Bash, MSYS2, Cygwin) | `bash --rcfile <dir>/prompt.bash -i` | `prompt.bash` |
//! | PowerShell 7, Windows PowerShell 5.1 | as at Full level, without the channel: `kernel.ps1` finds none and marks the user's prompt instead | none |
//! | fish (not on a Windows host) | `fish -i`, with `<dir>/fish-prompt-data` first on `XDG_DATA_DIRS` | `fish-prompt-data/fish/vendor_conf.d/console-prompt.fish` |
//!
//! The two fish plans use two data directories: fish loads every file of a `vendor_conf.d`, and
//! one integration directory serves every session of a build.
//!
//! A launch that asks for Full level gets a Prompt-level plan where the shell has no Full-level
//! kernel on this host, or one that is not adopted (fish), but has a Prompt-level integration
//! (cmd, Git Bash, fish); the plan's [`BootstrapPlan::level`] says which. A PowerShell kernel that cannot run (no channel, a
//! language mode that forbids it, a channel that ended) marks the user's prompt itself, so a
//! Full-level PowerShell session can continue at Prompt level ([`BootstrapPlan::prompt`]).

use std::path::Path;

use console_domain::env::ExecEnv;
use console_domain::kernel::{KernelLevel, LaunchSpec};

use crate::error::KernelError;
use crate::shell::ShellKind;

/// The environment variable that names the channel's pipe ends.
pub const CHANNEL_VARIABLE: &str = "CONSOLE_KERNEL_CHANNEL";

/// The variables a plan sets for the integration: an inherited value of any of them is
/// replaced, never kept. Console's other variables (`CONSOLE_KERNEL_SESSION_ID`, spec §6.7)
/// pass through.
const PLAN_VARIABLES: &[&str] = &[
    CHANNEL_VARIABLE,
    "CONSOLE_KERNEL_LOGIN",
    "CONSOLE_KERNEL_ZDOTDIR",
    "CONSOLE_KERNEL_XDG_DATA_DIRS",
];

/// cmd's prompt when the user has none (cmd's own default).
const CMD_DEFAULT_PROMPT: &str = "$P$G";

const POWERSHELL: &str = include_str!("scripts/kernel.ps1");
const BASH: &str = include_str!("scripts/kernel.bash");
const ZSH_ENV: &str = include_str!("scripts/zsh/zshenv.zsh");
const ZSH_PROFILE: &str = include_str!("scripts/zsh/zprofile.zsh");
const ZSH_RC: &str = include_str!("scripts/zsh/zshrc.zsh");
const ZSH_LOGIN: &str = include_str!("scripts/zsh/zlogin.zsh");
const FISH: &str = include_str!("scripts/kernel.fish");
const BASH_PROMPT: &str = include_str!("scripts/prompt.bash");
const FISH_PROMPT: &str = include_str!("scripts/prompt.fish");

/// How the shell names the two inherited pipe ends of the channel: what
/// `console_pty::InheritedPipe::child_name` returns for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelNames {
    /// The read end of the pipe the host writes into.
    pub from_host: String,
    /// The write end of the pipe the host reads from.
    pub to_host: String,
}

/// What a plan is computed from.
#[derive(Debug, Clone, Copy)]
pub struct BootstrapRequest<'a> {
    /// The launch spec of the kernel session (spec §2.5).
    pub spec: &'a LaunchSpec,
    /// The complete environment the session would get without integration (spec §6.7).
    pub base_env: &'a [(String, String)],
    /// The channel's pipe ends as the child will name them; a Full-level plan needs them, a
    /// Prompt-level plan uses none.
    pub channel: Option<&'a ChannelNames>,
    /// The Console-owned, versioned integration directory the plan's files go into.
    pub integration_dir: &'a Path,
    /// Whether the session runs on a Windows host. POSIX shells there are MSYS2 or Cygwin
    /// builds (Git Bash), which give a program started by a native parent no descriptor for an
    /// inherited handle other than the standard three: no Full level for them (K.md); bash has
    /// a Prompt-level plan there.
    pub windows: bool,
}

/// One file to write into the integration directory before the shell starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFile {
    /// Path relative to the integration directory, with `/` as separator.
    pub relative_path: String,
    /// The file's contents (LF line endings).
    pub contents: String,
}

/// What a shell's Prompt-level integration writes ([`crate::marker`]: `A`, `B`, and maybe `C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptMarkers {
    /// The shell writes the execute marker `C` after its echo of an accepted line (bash's
    /// `PS0`). Without it the echo of a typed line is the first line the terminal shows after
    /// the input marker (cmd, PowerShell).
    pub execute: bool,
    /// The shell's markers carry the session's nonce (bash, PowerShell): a marker without it is
    /// no boundary. cmd can keep no nonce from its programs.
    pub nonce: bool,
    /// What the shell shows when it waits for the next line of an unfinished command (cmd's
    /// `More? `, PowerShell's `>> `), where a host that types text line by line types the next
    /// line. `None`: the shell takes multi-line text as one bracketed paste (bash).
    pub continuation: Option<&'static str>,
}

/// cmd's markers: no status, no nonce, no execute marker; `More? ` for a continued line.
const CMD_MARKERS: PromptMarkers =
    PromptMarkers { execute: false, nonce: false, continuation: Some("More? ") };

/// bash's markers (`prompt.bash`): status, nonce, and `C` in `PS0`.
const BASH_MARKERS: PromptMarkers =
    PromptMarkers { execute: true, nonce: true, continuation: None };

/// PowerShell's markers (`kernel.ps1` without its kernel): status and nonce; `>> ` for a
/// continued line.
const POWERSHELL_MARKERS: PromptMarkers =
    PromptMarkers { execute: false, nonce: true, continuation: Some(">> ") };

/// fish's markers (`prompt.fish`): status, nonce, and `C` at `fish_preexec`; fish takes
/// multi-line text as one bracketed paste.
const FISH_MARKERS: PromptMarkers =
    PromptMarkers { execute: true, nonce: true, continuation: None };

/// How to start one shell with its integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapPlan {
    /// The shell.
    pub shell: ShellKind,
    /// The level the plan starts the shell at: Full (with the kernel channel) or Prompt.
    pub level: KernelLevel,
    /// The shell's prompt markers at Prompt level: for a Prompt-level plan, and for a
    /// Full-level plan whose kernel marks the prompt when it cannot run (PowerShell). `None`:
    /// the shell has no Prompt level here.
    pub prompt: Option<PromptMarkers>,
    /// The program, as in the launch spec.
    pub program: String,
    /// The arguments.
    pub args: Vec<String>,
    /// The complete environment of the shell.
    pub env: Vec<(String, String)>,
    /// Files to write into the integration directory first.
    pub files: Vec<PlanFile>,
}

/// The Prompt-level markers `shell` writes on this host, if it has a Prompt level here.
fn prompt_markers(shell: ShellKind, windows: bool) -> Option<PromptMarkers> {
    match shell {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => Some(POWERSHELL_MARKERS),
        ShellKind::Cmd => Some(CMD_MARKERS),
        ShellKind::Bash if windows => Some(BASH_MARKERS),
        ShellKind::Fish if !windows => Some(FISH_MARKERS),
        ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish => None,
    }
}

/// Whether `shell` has a Full-level kernel on this host: an adopted one, or with `unadopted`
/// also fish's (K.md "M3-05").
fn full_here(shell: ShellKind, windows: bool, unadopted: bool) -> bool {
    match shell {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => true,
        ShellKind::Bash | ShellKind::Zsh => !windows,
        ShellKind::Fish => unadopted && !windows,
        ShellKind::Cmd => false,
    }
}

/// Computes the plan that starts `request.spec` with its integration: at Full level when the
/// spec asks for it and the shell has a Full-level kernel on this host, otherwise at Prompt
/// level when the shell has a Prompt-level integration here (spec §4.2).
///
/// Fails with [`KernelError::UnsupportedShell`] for a program without either,
/// [`KernelError::UnsupportedArgument`] when the launch spec's arguments would replace the
/// loop or keep the shell from drawing its prompt (a command or script to run, cmd's `/q`),
/// [`KernelError::UnsupportedEnvironment`] for WSL2 (the WSL agent starts those, spec §6.10),
/// [`KernelError::RawLevel`] when the spec asks for Raw level, and [`KernelError::NoChannel`]
/// for a Full-level plan without the channel's names. The caller then runs the session at
/// another level (spec §4.2).
pub fn plan(request: &BootstrapRequest<'_>) -> Result<BootstrapPlan, KernelError> {
    plan_with(request, false)
}

/// Like [`plan`], but a launch that asks for Full level also gets a kernel that is not adopted:
/// fish's (`kernel.fish`, K.md "M3-05", spec §13.6), whose programs can reach the channel. For
/// the contract suite and K.md's probes only; a session host calls [`plan`].
#[doc(hidden)]
pub fn plan_with_unadopted_kernels(
    request: &BootstrapRequest<'_>,
) -> Result<BootstrapPlan, KernelError> {
    plan_with(request, true)
}

fn plan_with(
    request: &BootstrapRequest<'_>,
    unadopted: bool,
) -> Result<BootstrapPlan, KernelError> {
    if request.spec.level == KernelLevel::Raw {
        return Err(KernelError::RawLevel);
    }
    if request.spec.env != ExecEnv::Host {
        return Err(KernelError::UnsupportedEnvironment);
    }
    let shell = ShellKind::detect(&request.spec.program).ok_or(KernelError::UnsupportedShell)?;
    let prompt = prompt_markers(shell, request.windows);
    let level = if request.spec.level == KernelLevel::Full
        && full_here(shell, request.windows, unadopted)
    {
        KernelLevel::Full
    } else if prompt.is_some() {
        KernelLevel::Prompt
    } else {
        return Err(KernelError::UnsupportedShell);
    };
    let mut env: Vec<(String, String)> = request
        .base_env
        .iter()
        .filter(|(name, _)| !PLAN_VARIABLES.iter().any(|owned| name.eq_ignore_ascii_case(owned)))
        .cloned()
        .collect();
    if level == KernelLevel::Full {
        let channel = request.channel.ok_or(KernelError::NoChannel)?;
        env.push((
            CHANNEL_VARIABLE.to_owned(),
            format!("{},{}", channel.from_host, channel.to_host),
        ));
    }
    let dir = request.integration_dir;
    let mut files = Vec::new();
    let args = match shell {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            let mut args = powershell_user_args(&request.spec.args)?;
            if !args.iter().any(|arg| arg.eq_ignore_ascii_case("-NoLogo")) {
                args.push("-NoLogo".into());
            }
            args.extend(["-NoExit".into(), "-Command".into(), powershell_text(request.windows)]);
            args
        }
        ShellKind::Cmd => {
            let mut args = cmd_user_args(&request.spec.args)?;
            let user = env
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case("PROMPT"))
                .map(|at| env.remove(at).1)
                .filter(|prompt| !prompt.is_empty())
                .unwrap_or_else(|| CMD_DEFAULT_PROMPT.to_owned());
            env.push(("PROMPT".into(), cmd_prompt(&user)));
            // Console's own text, no file: the code page (spec §5.8 item 4). The PTY adapter
            // passes each argument of the command as data (quoted), so the program's path may
            // hold any character.
            let root = env
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("SystemRoot"))
                .map(|(_, value)| value.trim_end_matches('\\').to_owned());
            let chcp = root.map_or_else(
                || "chcp.com".to_owned(),
                |root| format!("{root}\\System32\\chcp.com"),
            );
            args.extend(["/k".into(), chcp, "65001".into()]);
            args
        }
        ShellKind::Bash if level == KernelLevel::Prompt => {
            if posix_login_args(&request.spec.args)? {
                env.push(("CONSOLE_KERNEL_LOGIN".into(), "1".into()));
            }
            files.push(PlanFile {
                relative_path: "prompt.bash".into(),
                contents: BASH_PROMPT.into(),
            });
            let rcfile = dir.join("prompt.bash").display().to_string();
            vec!["--rcfile".into(), rcfile, "-i".into()]
        }
        ShellKind::Bash => {
            if bash_user_args(&request.spec.args)? {
                env.push(("CONSOLE_KERNEL_LOGIN".into(), "1".into()));
            }
            files.push(PlanFile { relative_path: "kernel.bash".into(), contents: BASH.into() });
            let rcfile = dir.join("kernel.bash").display().to_string();
            vec!["--rcfile".into(), rcfile, "-i".into()]
        }
        ShellKind::Zsh => {
            let login = posix_login_args(&request.spec.args)?;
            if let Some(at) = env.iter().position(|(name, _)| name == "ZDOTDIR") {
                let (_, value) = env.remove(at);
                env.push(("CONSOLE_KERNEL_ZDOTDIR".into(), value));
            }
            env.push(("ZDOTDIR".into(), dir.join("zsh").display().to_string()));
            for (name, contents) in [
                (".zshenv", ZSH_ENV),
                (".zprofile", ZSH_PROFILE),
                (".zshrc", ZSH_RC),
                (".zlogin", ZSH_LOGIN),
            ] {
                files.push(PlanFile {
                    relative_path: format!("zsh/{name}"),
                    contents: contents.into(),
                });
            }
            let mut args = vec!["-i".to_owned()];
            if login {
                args.push("-l".into());
            }
            args
        }
        ShellKind::Fish => {
            let login = posix_login_args(&request.spec.args)?;
            let (data_dir, file, contents) = if level == KernelLevel::Full {
                ("fish-data", "console-kernel.fish", FISH)
            } else {
                ("fish-prompt-data", "console-prompt.fish", FISH_PROMPT)
            };
            let data = dir.join(data_dir).display().to_string();
            let existing = match env.iter().position(|(name, _)| name == "XDG_DATA_DIRS") {
                Some(at) => {
                    let (_, value) = env.remove(at);
                    env.push(("CONSOLE_KERNEL_XDG_DATA_DIRS".into(), value.clone()));
                    value
                }
                // The XDG default, which fish uses when the variable is unset.
                None => "/usr/local/share:/usr/share".into(),
            };
            env.push(("XDG_DATA_DIRS".into(), format!("{data}:{existing}")));
            files.push(PlanFile {
                relative_path: format!("{data_dir}/fish/vendor_conf.d/{file}"),
                contents: contents.into(),
            });
            let mut args = vec!["-i".to_owned()];
            if login {
                args.push("-l".into());
            }
            args
        }
    };
    Ok(BootstrapPlan {
        shell,
        level,
        prompt,
        program: request.spec.program.clone(),
        args,
        env,
        files,
    })
}

/// cmd's `PROMPT` at Prompt level: the prompt marker (no exit status: cmd cannot report one)
/// and the directory (OSC 9;9, `$P`) before the user's prompt, the input marker after it
/// (`crate::marker`). cmd writes `$E` as ESC.
fn cmd_prompt(user: &str) -> String {
    format!("$E]7711;A;;$E\\$E]9;9;$P$E\\{user}$E]7711;B$E\\")
}

/// The user's cmd.exe arguments that the bootstrap keeps: plain switches (`/d`, `/a`, `/u`,
/// `/e:on`, `/v:on`, …). `/c`, `/k`, `/r`, and `/s` would replace or reshape the command the
/// plan gives, and `/q` turns echo off, with which cmd draws no prompt at all.
fn cmd_user_args(args: &[String]) -> Result<Vec<String>, KernelError> {
    args.iter()
        .map(|arg| {
            let lower = arg.to_ascii_lowercase();
            let bytes = lower.as_bytes();
            let switch = matches!(bytes, [b'/', letter, ..] if letter.is_ascii_alphabetic())
                && (bytes.len() == 2
                    || (bytes.len() > 3
                        && bytes[2] == b':'
                        && bytes[3..].iter().all(u8::is_ascii_alphanumeric)));
            let refused = matches!(bytes.get(1), Some(b'c' | b'k' | b'r' | b's' | b'q'));
            if switch && !refused {
                Ok(arg.clone())
            } else {
                Err(KernelError::UnsupportedArgument(arg.clone()))
            }
        })
        .collect()
}

/// The version of the integration files: the package version and a digest of every script
/// (FNV-1a, 64 bits). It names the versioned directory the files are written to
/// (`console_platform::dirs::Dirs::integration_dir`), so that a build whose scripts differ never
/// rewrites a file that a running shell may still read (spec §6.8).
#[must_use]
pub fn integration_version() -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for script in
        [POWERSHELL, BASH, ZSH_ENV, ZSH_PROFILE, ZSH_RC, ZSH_LOGIN, FISH, BASH_PROMPT, FISH_PROMPT]
    {
        // A zero byte after each script keeps the boundaries between them in the digest.
        for byte in script.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{}-{hash:016x}", env!("CARGO_PKG_VERSION"))
}

/// The PowerShell kernel as the inline `-Command` text for Windows (`windows`) or POSIX: the
/// script without its comment lines, blank lines, and indentation (the command line of a Windows
/// process holds at most 32,767 characters; the script has no string that spans lines, so no
/// leading blank is part of one), and without the other platform's sections (`# [windows]`,
/// `# [posix]`, up to `# [all]`), so that neither text carries code it never runs.
pub fn powershell_text(windows: bool) -> String {
    let mut text = String::with_capacity(POWERSHELL.len());
    let mut keep = true;
    for line in POWERSHELL.lines() {
        let code = line.trim_start();
        match code {
            "# [windows]" => keep = windows,
            "# [posix]" => keep = !windows,
            "# [all]" => keep = true,
            _ => {}
        }
        if !keep || code.is_empty() || code.starts_with('#') {
            continue;
        }
        text.push_str(code);
        text.push('\n');
    }
    text
}

/// The user's PowerShell arguments that the bootstrap keeps: switches that change nothing about
/// how commands are read. Anything that names a command or a script would replace the loop.
///
/// `-NoProfile` is refused too: `-NoProfile` together with an inline `-Command` text is the
/// shape Microsoft Defender classified as malware on the development machine (ADR-102
/// Amendment B), and Console never runs that shape. A profile that asks for no profiles runs at
/// Prompt level, where nothing inline is passed.
fn powershell_user_args(args: &[String]) -> Result<Vec<String>, KernelError> {
    const KEPT: &[&str] = &["-nologo", "-noprofileloadtime", "-login", "-l", "-mta", "-sta"];
    args.iter()
        .map(|arg| {
            if KEPT.contains(&arg.to_ascii_lowercase().as_str()) {
                Ok(arg.clone())
            } else {
                Err(KernelError::UnsupportedArgument(arg.clone()))
            }
        })
        .collect()
}

/// bash: whether the user asked for a login shell. bash ignores `--rcfile` for login shells,
/// so the kernel file loads the login files itself (`CONSOLE_KERNEL_LOGIN`).
fn bash_user_args(args: &[String]) -> Result<bool, KernelError> {
    posix_login_args(args)
}

/// zsh, fish, bash: `-l`/`--login` (login shell) and `-i` (already implied) are kept; anything
/// else would change what the shell reads.
fn posix_login_args(args: &[String]) -> Result<bool, KernelError> {
    let mut login = false;
    for arg in args {
        match arg.as_str() {
            "-l" | "--login" => login = true,
            "-i" | "--interactive" => {}
            _ => return Err(KernelError::UnsupportedArgument(arg.clone())),
        }
    }
    Ok(login)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn spec(program: &str, args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            env: ExecEnv::Host,
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        }
    }

    fn plan_for(
        spec: &LaunchSpec,
        base: &[(String, String)],
        windows: bool,
    ) -> Result<BootstrapPlan, KernelError> {
        plan_by(plan, spec, base, windows)
    }

    /// [`plan_for`] through `planner`.
    fn plan_by(
        planner: fn(&BootstrapRequest<'_>) -> Result<BootstrapPlan, KernelError>,
        spec: &LaunchSpec,
        base: &[(String, String)],
        windows: bool,
    ) -> Result<BootstrapPlan, KernelError> {
        let channel = ChannelNames { from_host: "612".into(), to_host: "616".into() };
        let dir = PathBuf::from("/data/console/integration/0.1.0");
        planner(&BootstrapRequest {
            spec,
            base_env: base,
            channel: Some(&channel),
            integration_dir: &dir,
            windows,
        })
    }

    fn at(level: KernelLevel, mut spec: LaunchSpec) -> LaunchSpec {
        spec.level = level;
        spec
    }

    fn value<'a>(plan: &'a BootstrapPlan, name: &str) -> Option<&'a str> {
        plan.env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    #[test]
    fn powershell_gets_the_inline_kernel_and_keeps_its_profiles() {
        for program in ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "powershell.exe"] {
            let plan = plan_for(&spec(program, &[]), &[], true).expect("plan");
            // Exactly these switches (spec §4.4 item 9 and COMMON): nothing about the execution
            // policy, no encoded command, and the profiles load (no -NoProfile).
            let n = plan.args.len();
            assert_eq!(plan.args[..n - 1], ["-NoLogo", "-NoExit", "-Command"]);
            assert_eq!(plan.args[n - 1], powershell_text(true));
            assert!(plan.files.is_empty());
            assert_eq!(value(&plan, CHANNEL_VARIABLE), Some("612,616"));
        }
    }

    /// The inline text drops indentation, which is safe only while no string of the script
    /// spans lines: every code line closes the single-quoted strings it opens, and there are no
    /// here-strings (the script has no double quote at all).
    #[test]
    fn no_string_of_the_powershell_kernel_spans_lines() {
        assert!(!POWERSHELL.contains("@'") && !POWERSHELL.contains('"'));
        for line in POWERSHELL.lines().filter(|line| !line.trim_start().starts_with('#')) {
            assert_eq!(line.matches('\'').count() % 2, 0, "{line}");
        }
    }

    #[test]
    fn the_inline_text_is_plain_and_fits_a_command_line() {
        for windows in [true, false] {
            let text = powershell_text(windows);
            assert!(text.is_ascii(), "ASCII only");
            assert!(!text.contains('"'), "no double quote: the text is one argument");
            assert!(!text.contains('\r'));
            assert!(text.lines().all(|line| !line.trim_start().starts_with('#')));
            assert!(text.len() < 16 * 1024, "{} characters", text.len());
            assert!(text.lines().all(|line| !line.starts_with([' ', '\t'])), "no indentation");
            assert!(
                text.contains("PSConsoleHostReadLine")
                    && text.contains("AnonymousPipeClientStream")
            );
        }
    }

    /// Each platform's text has exactly one of the two channel sections (a mistyped section
    /// marker would leave a section in both), the Windows text carries no POSIX code, and
    /// neither text contains a word that PowerShell's script-block logging reports as suspicious
    /// (event 4104, level Warning): PowerShell's whole list (`s_signatures` in its
    /// `CompiledScriptBlock.cs`), compared as PowerShell does, ignoring case, anywhere in the text.
    #[test]
    fn each_platform_gets_its_own_text_without_suspicious_words() {
        let windows = powershell_text(true);
        let posix = powershell_text(false);
        for text in [&windows, &posix] {
            assert_eq!(text.matches("$in = ").count(), 1, "{text}");
            assert_eq!(text.matches("$out = ").count(), 1, "{text}");
        }
        assert!(!windows.contains("/dev/fd") && !windows.contains("FileStream"), "{windows}");
        assert!(posix.contains("/dev/fd"));
        for text in [&windows, &posix] {
            let text = text.to_ascii_lowercase();
            for word in SUSPICIOUS {
                assert!(!text.contains(&word.to_ascii_lowercase()), "{word}");
            }
        }
    }

    /// PowerShell's list of suspicious script-block content (`CompiledScriptBlock.cs`).
    const SUSPICIOUS: &[&str] = &[
        "Add-Type",
        "DllImport",
        "DefineDynamicAssembly",
        "DefineDynamicModule",
        "DefineType",
        "DefineConstructor",
        "CreateType",
        "DefineLiteral",
        "DefineEnum",
        "DefineField",
        "ILGenerator",
        "Emit",
        "UnverifiableCodeAttribute",
        "DefinePInvokeMethod",
        "GetTypes",
        "GetAssemblies",
        "Methods",
        "Properties",
        "GetConstructor",
        "GetConstructors",
        "GetDefaultMembers",
        "GetEvent",
        "GetEvents",
        "GetField",
        "GetFields",
        "GetInterface",
        "GetInterfaceMap",
        "GetInterfaces",
        "GetMember",
        "GetMembers",
        "GetMethod",
        "GetMethods",
        "GetNestedType",
        "GetNestedTypes",
        "GetProperties",
        "GetProperty",
        "InvokeMember",
        "MakeArrayType",
        "MakeByRefType",
        "MakeGenericType",
        "MakePointerType",
        "DeclaringMethod",
        "DeclaringType",
        "ReflectedType",
        "TypeHandle",
        "TypeInitializer",
        "UnderlyingSystemType",
        "InteropServices",
        "Marshal",
        "AllocHGlobal",
        "PtrToStructure",
        "StructureToPtr",
        "FreeHGlobal",
        "IntPtr",
        "MemoryStream",
        "DeflateStream",
        "FromBase64String",
        "EncodedCommand",
        "Bypass",
        "ToBase64String",
        "ExpandString",
        "GetPowerShell",
        "OpenProcess",
        "VirtualAlloc",
        "VirtualFree",
        "WriteProcessMemory",
        "CreateUserThread",
        "CloseHandle",
        "GetDelegateForFunctionPointer",
        "kernel32",
        "CreateThread",
        "memcpy",
        "LoadLibrary",
        "GetModuleHandle",
        "GetProcAddress",
        "VirtualProtect",
        "FreeLibrary",
        "ReadProcessMemory",
        "CreateRemoteThread",
        "AdjustTokenPrivileges",
        "WriteByte",
        "WriteInt32",
        "OpenThreadToken",
        "PtrToString",
        "ZeroFreeGlobalAllocUnicode",
        "OpenProcessToken",
        "GetTokenInformation",
        "SetThreadToken",
        "ImpersonateLoggedOnUser",
        "RevertToSelf",
        "GetLogonSessionData",
        "CreateProcessWithToken",
        "DuplicateTokenEx",
        "OpenWindowStation",
        "OpenDesktop",
        "MiniDumpWriteDump",
        "AddSecurityPackage",
        "EnumerateSecurityPackages",
        "GetProcessHandle",
        "DangerousGetHandle",
        "CryptoServiceProvider",
        "Cryptography",
        "RijndaelManaged",
        "SHA1Managed",
        "CryptoStream",
        "CreateEncryptor",
        "CreateDecryptor",
        "TransformFinalBlock",
        "DeviceIoControl",
        "SetInformationProcess",
        "PasswordDeriveBytes",
        "GetAsyncKeyState",
        "GetKeyboardState",
        "GetForegroundWindow",
        "BindingFlags",
        "NonPublic",
        "ScriptBlockLogging",
        "LogPipelineExecutionDetails",
        "ProtectedEventLogging",
    ];

    #[test]
    fn user_arguments_that_would_replace_the_loop_are_refused() {
        for (program, args) in [
            ("pwsh", &["-Command", "Get-Date"][..]),
            ("pwsh", &["-File", "x.ps1"][..]),
            ("powershell.exe", &["-c", "Get-Date"][..]),
            ("/bin/bash", &["-c", "ls"][..]),
            ("/bin/bash", &["script.sh"][..]),
            ("/usr/bin/zsh", &["-c", "ls"][..]),
            ("/usr/bin/fish", &["-c", "ls"][..]),
        ] {
            assert!(
                matches!(
                    plan_for(&spec(program, args), &[], false),
                    Err(KernelError::UnsupportedArgument(_))
                ),
                "{program} {args:?}"
            );
        }
        let plan =
            plan_for(&spec("pwsh", &["-NoLogo", "-Mta"]), &[], false).expect("switches are kept");
        assert_eq!(plan.args[..3], ["-NoLogo", "-Mta", "-NoExit"]);
        // -NoProfile with the inline kernel text is a shape Console never runs (ADR-102
        // Amendment B): such a profile runs at Prompt level.
        for no_profile in ["-NoProfile", "-noprofile"] {
            assert!(matches!(
                plan_for(&spec("pwsh", &[no_profile]), &[], true),
                Err(KernelError::UnsupportedArgument(arg)) if arg == no_profile
            ));
        }
    }

    /// Spec §4.2: Raw level has no integration; PowerShell at Prompt level is started as at
    /// Full level but without the channel, so its kernel marks the prompt instead; and a Full
    /// plan of PowerShell says that its kernel can continue at Prompt level.
    #[test]
    fn levels_raw_prompt_and_full() {
        assert!(matches!(
            plan_for(&at(KernelLevel::Raw, spec("pwsh", &[])), &[], true),
            Err(KernelError::RawLevel)
        ));
        let base = vec![("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned())];
        let prompt =
            plan_for(&at(KernelLevel::Prompt, spec("pwsh", &[])), &base, true).expect("plan");
        assert_eq!(prompt.level, KernelLevel::Prompt);
        assert_eq!(value(&prompt, CHANNEL_VARIABLE), None, "no channel, not even an inherited one");
        assert_eq!(prompt.args.last(), Some(&powershell_text(true)));
        assert_eq!(prompt.prompt, Some(POWERSHELL_MARKERS));
        let full = plan_for(&spec("pwsh", &[]), &[], true).expect("plan");
        assert_eq!((full.level, full.prompt), (KernelLevel::Full, prompt.prompt));
        // A Full plan needs the channel's names.
        let dir = PathBuf::from("/data");
        let request = BootstrapRequest {
            spec: &spec("pwsh", &[]),
            base_env: &[],
            channel: None,
            integration_dir: &dir,
            windows: true,
        };
        assert!(matches!(plan(&request), Err(KernelError::NoChannel)));
        // bash and zsh on a POSIX host: Full, with no Prompt level of their own.
        let bash = plan_for(&spec("/bin/bash", &[]), &[], false).expect("plan");
        assert_eq!((bash.level, bash.prompt), (KernelLevel::Full, None));
        assert!(matches!(
            plan_for(&at(KernelLevel::Prompt, spec("/usr/bin/zsh", &[])), &[], false),
            Err(KernelError::UnsupportedShell)
        ));
    }

    /// fish: Prompt level from `prompt.fish` in a data directory of its own, so that a
    /// Full-level fish of the same build, whose kernel lives in the same integration directory,
    /// never loads it (fish loads every file of a `vendor_conf.d`); no channel, not even an
    /// inherited one. The Full-level kernel is planned only for the contract suite.
    #[test]
    fn fish_runs_at_prompt_level_from_a_data_directory_of_its_own() {
        let base = vec![
            ("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned()),
            ("XDG_DATA_DIRS".to_owned(), "/usr/share".to_owned()),
        ];
        let prompt =
            plan_for(&at(KernelLevel::Prompt, spec("/usr/bin/fish", &["-l"])), &base, false)
                .expect("plan");
        assert_eq!((prompt.level, prompt.prompt), (KernelLevel::Prompt, Some(FISH_MARKERS)));
        assert_eq!(prompt.args, ["-i", "-l"]);
        assert_eq!(value(&prompt, CHANNEL_VARIABLE), None);
        let dirs = value(&prompt, "XDG_DATA_DIRS").expect("set");
        assert!(dirs.ends_with("fish-prompt-data:/usr/share"), "{dirs}");
        assert_eq!(value(&prompt, "CONSOLE_KERNEL_XDG_DATA_DIRS"), Some("/usr/share"));
        assert_eq!(
            prompt.files.iter().map(|f| f.relative_path.as_str()).collect::<Vec<_>>(),
            ["fish-prompt-data/fish/vendor_conf.d/console-prompt.fish"]
        );
        assert_eq!(prompt.files[0].contents, FISH_PROMPT);
        let probes =
            plan_by(plan_with_unadopted_kernels, &spec("/usr/bin/fish", &[]), &base, false)
                .expect("plan");
        assert_eq!((probes.level, probes.prompt), (KernelLevel::Full, Some(FISH_MARKERS)));
        assert_eq!(
            probes.files[0].relative_path,
            "fish-data/fish/vendor_conf.d/console-kernel.fish"
        );
        assert_eq!(probes.files[0].contents, FISH);
        assert_eq!(value(&probes, CHANNEL_VARIABLE), Some("612,616"));
    }

    /// fish's kernel is not adopted (K.md "M3-05"): a launch that asks for Full level gets the
    /// Prompt-level plan, without the channel, so the session host drops the pipes it made.
    #[test]
    fn an_explicit_full_launch_of_fish_gets_prompt_level() {
        let base = vec![("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned())];
        let fish = spec("/usr/bin/fish", &[]);
        assert_eq!(fish.level, KernelLevel::Full);
        let plan = plan_for(&fish, &base, false).expect("plan");
        assert_eq!((plan.level, plan.prompt), (KernelLevel::Prompt, Some(FISH_MARKERS)));
        assert_eq!(value(&plan, CHANNEL_VARIABLE), None);
        assert_eq!(
            plan.files.iter().map(|f| f.relative_path.as_str()).collect::<Vec<_>>(),
            ["fish-prompt-data/fish/vendor_conf.d/console-prompt.fish"]
        );
        // Every adopted kernel is planned the same either way.
        for program in ["/bin/bash", "/usr/bin/zsh", "/usr/bin/pwsh"] {
            assert_eq!(
                plan_for(&spec(program, &[]), &base, false).expect("plan"),
                plan_by(plan_with_unadopted_kernels, &spec(program, &[]), &base, false)
                    .expect("plan"),
                "{program}"
            );
        }
    }

    #[test]
    fn bash_reads_the_kernel_file_and_a_login_shell_loads_its_files_itself() {
        let plan = plan_for(&spec("/bin/bash", &["-l"]), &[], false).expect("plan");
        assert_eq!(plan.args[0], "--rcfile");
        assert!(plan.args[1].ends_with("kernel.bash"));
        assert_eq!(plan.args[2], "-i");
        assert_eq!(value(&plan, "CONSOLE_KERNEL_LOGIN"), Some("1"));
        assert_eq!(plan.files[0].relative_path, "kernel.bash");
        // On a Windows host the POSIX shells are MSYS2 or Cygwin builds: no Full-level plan;
        // zsh and fish have no Prompt level there either.
        for program in ["C:\\msys64\\usr\\bin\\zsh.exe", "C:\\msys64\\usr\\bin\\fish.exe"] {
            assert!(
                matches!(
                    plan_for(&spec(program, &[]), &[], true),
                    Err(KernelError::UnsupportedShell)
                ),
                "{program}"
            );
        }
    }

    /// ADR-102: Git Bash runs at Prompt level, also when Full level is asked for: its own rc
    /// file, no channel, and a login shell (Git Bash's own profile) loads its files through it.
    #[test]
    fn git_bash_runs_at_prompt_level() {
        let base = vec![("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned())];
        for level in [KernelLevel::Full, KernelLevel::Prompt] {
            let program = "C:\\Program Files\\Git\\bin\\bash.exe";
            let plan =
                plan_for(&at(level, spec(program, &["--login", "-i"])), &base, true).expect("plan");
            assert_eq!(plan.level, KernelLevel::Prompt);
            assert_eq!(plan.prompt, Some(BASH_MARKERS));
            assert_eq!(plan.args[0], "--rcfile");
            assert!(plan.args[1].ends_with("prompt.bash"), "{}", plan.args[1]);
            assert_eq!(plan.args[2], "-i");
            assert_eq!(value(&plan, "CONSOLE_KERNEL_LOGIN"), Some("1"));
            assert_eq!(value(&plan, CHANNEL_VARIABLE), None);
            assert_eq!(plan.files[0].relative_path, "prompt.bash");
        }
        assert!(matches!(
            plan_for(&spec("C:\\Program Files\\Git\\bin\\bash.exe", &["-c", "ls"]), &[], true),
            Err(KernelError::UnsupportedArgument(_))
        ));
    }

    /// cmd.exe (spec §4.4 table, §13.6): Prompt level through `PROMPT`, which wraps the user's
    /// own prompt (or cmd's default) in the markers; `/k` runs only Console's own text, each
    /// argument passed as data (a Windows directory with a space and `&()^%` stays one
    /// argument); switches that run a command or turn the prompt off make no plan.
    #[test]
    fn cmd_marks_its_prompt_through_the_environment() {
        let cmd = "C:\\Windows\\System32\\cmd.exe";
        let hostile = "C:\\Win dows &()^%x%";
        let base = vec![("SystemRoot".to_owned(), format!("{hostile}\\"))];
        let plan = plan_for(&spec(cmd, &["/d"]), &base, true).expect("plan");
        assert_eq!(plan.level, KernelLevel::Prompt);
        assert_eq!(plan.prompt, Some(CMD_MARKERS));
        let chcp = format!("{hostile}\\System32\\chcp.com");
        assert_eq!(plan.args, ["/d", "/k", chcp.as_str(), "65001"], "Console's own text");
        assert!(plan.files.is_empty());
        let plan = plan_for(&spec(cmd, &[]), &[], true).expect("plan");
        assert_eq!(plan.args, ["/k", "chcp.com", "65001"]);
        assert_eq!(
            value(&plan, "PROMPT"),
            Some("$E]7711;A;;$E\\$E]9;9;$P$E\\$P$G$E]7711;B$E\\"),
            "cmd's default prompt"
        );
        let base = vec![("Prompt".to_owned(), "TEST$G$S".to_owned())];
        let plan = plan_for(&spec(cmd, &[]), &base, true).expect("plan");
        assert_eq!(plan.env.iter().filter(|(n, _)| n.eq_ignore_ascii_case("prompt")).count(), 1);
        assert_eq!(
            value(&plan, "PROMPT"),
            Some("$E]7711;A;;$E\\$E]9;9;$P$E\\TEST$G$S$E]7711;B$E\\")
        );
        for refused in ["/c", "/K", "/r", "/q", "/s", "dir", "/v:on&x", "/"] {
            assert!(
                matches!(
                    plan_for(&spec(cmd, &[refused]), &[], true),
                    Err(KernelError::UnsupportedArgument(arg)) if arg == refused
                ),
                "{refused}"
            );
        }
        let kept = plan_for(&spec(cmd, &["/e:on", "/V:ON", "/u"]), &[], true).expect("plan");
        assert_eq!(kept.args[..3], ["/e:on", "/V:ON", "/u"]);
    }

    #[test]
    fn zsh_and_fish_chain_to_the_user_configuration() {
        let base = vec![
            ("ZDOTDIR".to_owned(), "/home/u/.config/zsh".to_owned()),
            ("XDG_DATA_DIRS".to_owned(), "/usr/share".to_owned()),
            ("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned()),
            ("console_kernel_login".to_owned(), "1".to_owned()),
            ("CONSOLE_KERNEL_SESSION_ID".to_owned(), "0193".to_owned()),
        ];
        let zsh = plan_for(&spec("/usr/bin/zsh", &[]), &base, false).expect("plan");
        assert_eq!(value(&zsh, "CONSOLE_KERNEL_ZDOTDIR"), Some("/home/u/.config/zsh"));
        assert!(value(&zsh, "ZDOTDIR").expect("set").ends_with("zsh"));
        assert_eq!(zsh.files.len(), 4);
        assert_eq!(
            zsh.env.iter().filter(|(name, _)| name == CHANNEL_VARIABLE).count(),
            1,
            "an inherited value is replaced, never kept"
        );
        assert_eq!(value(&zsh, CHANNEL_VARIABLE), Some("612,616"));
        assert_eq!(value(&zsh, "console_kernel_login"), None, "the plan's own variables go");
        // Spec §6.7: Console's own variables reach the kernel.
        assert_eq!(value(&zsh, "CONSOLE_KERNEL_SESSION_ID"), Some("0193"));

        let fish = plan_for(&spec("/usr/bin/fish", &["-l"]), &base, false).expect("plan");
        let dirs = value(&fish, "XDG_DATA_DIRS").expect("set");
        assert!(dirs.ends_with("fish-prompt-data:/usr/share"), "{dirs}");
        assert_eq!(value(&fish, "CONSOLE_KERNEL_XDG_DATA_DIRS"), Some("/usr/share"));
        assert_eq!(fish.args, ["-i", "-l"]);
    }

    #[test]
    fn other_programs_and_wsl_have_no_plan() {
        assert!(matches!(
            plan_for(&spec("C:\\Python\\python.exe", &[]), &[], true),
            Err(KernelError::UnsupportedShell)
        ));
        let mut wsl = spec("/bin/bash", &[]);
        wsl.env = ExecEnv::Wsl { distro: "Ubuntu".into() };
        assert!(matches!(plan_for(&wsl, &[], true), Err(KernelError::UnsupportedEnvironment)));
    }

    #[test]
    fn scripts_are_ascii_with_lf_line_endings() {
        for (name, script) in [
            ("kernel.ps1", POWERSHELL),
            ("kernel.bash", BASH),
            ("zshenv", ZSH_ENV),
            ("zprofile", ZSH_PROFILE),
            ("zshrc", ZSH_RC),
            ("zlogin", ZSH_LOGIN),
            ("kernel.fish", FISH),
            ("prompt.bash", BASH_PROMPT),
            ("prompt.fish", FISH_PROMPT),
        ] {
            assert!(script.is_ascii(), "{name}");
            assert!(!script.contains('\r'), "{name}");
        }
    }
}
