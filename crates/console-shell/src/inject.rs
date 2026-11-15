//! The launch plan that injects the integration without touching a user file (spec §5.4
//! "Injection", ADR-008 decisions 4, 5 and 7).

use std::fmt;
use std::path::{Path, PathBuf};

use crate::detect::ShellKind;
use crate::scripts;
use crate::token::BootstrapToken;

/// The environment variable that carries the bootstrap token to the injected script
/// (ADR-008 Amendment B). The script takes it out of the environment in its first
/// statements, before anything else of Console's runs.
pub const TOKEN_ENV: &str = "CONSOLE_BOOTSTRAP_TOKEN";

/// A switch for tests, read and removed by the injected scripts next to [`TOKEN_ENV`]. It can
/// only take the cryptographic random source away or pick another one, never a weaker one:
/// `none` makes a script behave as on a system without such a source (it spends the token
/// on a hello without a nonce and stays on the open channel), and `urandom` makes bash 5.1
/// and later read `/dev/urandom` as older versions do. No plan sets it.
pub const REKEY_SOURCE_ENV: &str = "CONSOLE_REKEY_SOURCE";

/// Whether `name` is one of the environment variables Console reserves: every name that
/// starts with `CONSOLE_` (compared without regard to ASCII case, as Windows compares names).
///
/// **The rule for the session host (spec §6.6: "Console-internal secrets are never
/// exported").** A session inherits no reserved variable, neither from the environment it is
/// built from (the daemon's own, a login shell's, the registry's) nor from the overrides of a
/// launch spec. The host builds a session's environment in three steps:
///
/// 1. it removes every reserved variable from the base environment and from the overrides;
/// 2. it sets the variables that spec §6.6 and §8.2 name, with this session's own values:
///    `CONSOLE_SESSION_ID`, `CONSOLE_CROP_SOCKET`, `CONSOLE_CROP_TOKEN`;
/// 3. it applies [`InjectionPlan::env`] on top.
///
/// Why none at all: a daemon may itself have been started from inside a Console session (a
/// developer does that every day), or from a shell that a test or build tool configured
/// through `CONSOLE_…` variables. What it would pass on is another session's identity and
/// CROP capability, or a switch that changes how the scripts behave. And a session that is
/// started without integration ([`IntegrationLevel::None`], `cmd.exe`) has no script that
/// would take a stray [`TOKEN_ENV`] out of the environment again.
pub fn is_reserved_env(name: &str) -> bool {
    const PREFIX: &str = "CONSOLE_";
    name.get(..PREFIX.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
}

/// What a session can report (spec §5.4 injection table, "Integration level").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegrationLevel {
    /// Prompt, input, output and end boundaries, command line, exit code, directory.
    Full,
    /// Prompt boundaries and directory, but no command line (and for `cmd.exe` no exit code).
    Partial,
    /// Nothing: the session is `NotIntegrated` (spec §5.4 segmentation states).
    None,
}

/// What [`plan_injection`] needs to know about the session that is about to start.
#[derive(Debug, Clone, Copy)]
pub struct InjectionRequest<'a> {
    /// The shell, usually from [`detect_shell`](crate::detect_shell)`(program)`.
    pub shell: ShellKind,
    /// The program to start, as the launch spec names it.
    pub program: &'a str,
    /// The user's arguments for it. They are kept; see [`plan_injection`] for the few that
    /// are replaced by an equivalent.
    pub args: &'a [String],
    /// The environment the session will start with. Only read: zsh's `ZDOTDIR`, fish's
    /// `XDG_DATA_DIRS` and cmd's `PROMPT` are chained to, not replaced. An empty slice is
    /// fine when none of them is set.
    pub env: &'a [(String, String)],
    /// The session's bootstrap token. Give the same token to
    /// [`SessionAuth::new`](crate::SessionAuth::new) when the plan carries it (it does
    /// whenever [`InjectionPlan::env`] names [`TOKEN_ENV`]).
    pub token: &'a BootstrapToken,
    /// Absolute directory, in the path syntax of the environment the shell runs in, below
    /// which the caller writes [`InjectionPlan::files`]: a per-user directory that carries
    /// [`INTEGRATION_VERSION`](crate::INTEGRATION_VERSION) in its path (ADR-008 decision 5).
    /// Required for every shell: with a relative or non-UTF-8 directory the plan is
    /// [`IntegrationLevel::None`] (see [`plan_injection`], also for `\…`, which Windows
    /// resolves against the current drive).
    pub integration_dir: &'a Path,
}

/// How to start the shell so that it reports to Console (spec §5.4 "Injection").
#[derive(Clone, PartialEq, Eq)]
pub struct InjectionPlan {
    /// The program to start: always the requested one.
    pub program: String,
    /// The arguments to start it with.
    pub args: Vec<String>,
    /// Variables to set on top of the session environment, after the session host has taken
    /// every reserved variable out of it ([`is_reserved_env`]). Contains [`TOKEN_ENV`]
    /// whenever a script will be there to take it out again, and never otherwise. On Windows
    /// the names must replace existing ones regardless of case (`Prompt` and `PROMPT` are one
    /// variable).
    ///
    /// The reserved names a plan can set, all of them removed by the script before the first
    /// prompt: [`TOKEN_ENV`] (every shell but cmd), `CONSOLE_BASH_LOGIN` (bash),
    /// `CONSOLE_USER_ZDOTDIR` (zsh), `CONSOLE_FISH_INJECT` and `CONSOLE_FISH_XDG_DATA_DIRS`
    /// (fish). The other names are the shell's own: `ZDOTDIR`, `XDG_DATA_DIRS`, `PROMPT`.
    ///
    /// **This field holds the bootstrap token as a plain string**, because an environment
    /// block has to. `Debug` of the plan redacts it; the field itself does not. Never log
    /// it, and drop the plan (and the environment block built from it) as soon as the shell
    /// is spawned: nothing overwrites these strings for the caller.
    pub env: Vec<(String, String)>,
    /// Files to write before the spawn, with their exact bytes (LF line endings). Every path
    /// is below the request's `integration_dir`; parent directories must be created. The
    /// contents depend only on the crate version, never on the session, so a file that is
    /// already there with the same bytes can be left alone.
    pub files: Vec<(PathBuf, Vec<u8>)>,
    /// What the session will be able to report.
    pub level: IntegrationLevel,
}

impl InjectionPlan {
    /// The plan for a session that is started exactly as requested, without integration.
    fn unchanged(req: &InjectionRequest<'_>) -> InjectionPlan {
        InjectionPlan {
            program: req.program.to_owned(),
            args: req.args.to_vec(),
            env: Vec::new(),
            files: Vec::new(),
            level: IntegrationLevel::None,
        }
    }
}

impl fmt::Debug for InjectionPlan {
    /// Shows the plan without the bootstrap token and without file contents.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(name, value)| {
                (name.as_str(), if name == TOKEN_ENV { "<redacted>" } else { value.as_str() })
            })
            .collect();
        let files: Vec<(&Path, usize)> =
            self.files.iter().map(|(path, bytes)| (path.as_path(), bytes.len())).collect();
        f.debug_struct("InjectionPlan")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &env)
            .field("files", &files)
            .field("level", &self.level)
            .finish()
    }
}

/// Plans the start of a shell with integration (spec §5.4 injection table). Never touches the
/// filesystem and never reads the process environment: the caller writes
/// [`InjectionPlan::files`], then spawns.
///
/// | Shell | Mechanism | Level |
/// |---|---|---|
/// | bash | `--init-file <dir>/console-init.bash`; `--login`/`-l` is replaced by `CONSOLE_BASH_LOGIN=1`, because bash ignores `--init-file` for login shells; the file says hello first and then loads the user's startup files itself | Full |
/// | zsh | `ZDOTDIR=<dir>/zsh` with four shims that source the user's files, the first of which says hello; the user's own `ZDOTDIR` travels in `CONSOLE_USER_ZDOTDIR` | Full |
/// | fish | `<dir>` prepended to `XDG_DATA_DIRS`; the script is `<dir>/fish/vendor_conf.d/000-console.fish` and puts `XDG_DATA_DIRS` back; `--features no-mark-prompt` turns off the OSC 133 fish 4 prints by itself | Full |
/// | pwsh, Windows PowerShell | the user's arguments, then `-NoExit -Command <bootstrap text>`; no file; the profiles are loaded by PowerShell itself, before the text, so what they start inherits the bootstrap token (which the text then spends on its hello) | Full |
/// | cmd | `PROMPT` with OSC 133 `D`/`A`/`B` (`aid=cmd`, `B` with `level=prompt`) and OSC 9;9 around the user's prompt; `/K <dir>\console-init.cmd` (a batch file that runs `chcp 65001`) when there are no arguments; no token | Partial |
///
/// The plan is [`IntegrationLevel::None`] — program and arguments exactly as requested, no
/// environment, no files — for an unknown shell, for arguments that are not known to leave
/// the shell interactive (`-c`, a script file, `-Command`, `-File`, …), and for an
/// `integration_dir` that is not a rooted UTF-8 path (below).
///
/// **A relative or non-UTF-8 `integration_dir` is refused for every shell**, PowerShell and
/// cmd included, although their plans write no file or only an optional one: the directory
/// is a precondition of the request ([`InjectionRequest::integration_dir`]), and a caller that
/// passes another one gets one answer for every shell, `IntegrationLevel::None`, instead of
/// a plan whose files it cannot place. The directory is never resolved against a current
/// directory: this function reads no process state. What is accepted is judged by the text:
/// a rooted path, `/…`, `\…`, `X:\…` or `X:/…`, so a POSIX directory planned on Windows for
/// WSL2 is accepted; `""`, `scripts`, `./scripts`, `~/scripts`, `C:` and `C:scripts` are not.
/// On Windows `\…` is rooted but **not absolute**: it is drive-relative, and names a directory
/// on the current drive of whichever process opens it (`\\server\share\…`, a UNC path, is
/// absolute). A Windows caller passes a drive-qualified or UNC directory.
///
/// The request's environment must already be free of reserved variables: see
/// [`is_reserved_env`] for what the session host strips and sets, and
/// [`InjectionPlan::env`] for what a plan adds.
pub fn plan_injection(req: &InjectionRequest<'_>) -> InjectionPlan {
    // Refused before the shell is looked at, so that the answer is the same for every shell.
    let Some(dir) = integration_dir(req) else {
        return InjectionPlan::unchanged(req);
    };
    let planned = match req.shell {
        ShellKind::Bash => bash(req, dir),
        ShellKind::Zsh => zsh(req, dir),
        ShellKind::Fish => fish(req, dir),
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => powershell(req),
        ShellKind::Cmd => Some(cmd(req, dir)),
        ShellKind::Unknown => None,
    };
    planned.unwrap_or_else(|| InjectionPlan::unchanged(req))
}

/// The integration directory as text, if it is rooted and UTF-8.
///
/// "Rooted" is judged by the text, not by the host's rules: the directory may belong to
/// another environment (a POSIX path planned on Windows for WSL2). On Windows a rooted `\…`
/// is drive-relative, not absolute (see [`plan_injection`]).
fn integration_dir<'a>(req: &InjectionRequest<'a>) -> Option<&'a str> {
    let dir = req.integration_dir.to_str()?;
    let bytes = dir.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    (dir.starts_with('/') || dir.starts_with('\\') || drive).then_some(dir)
}

/// Appends `parts` to `dir` with the separator `dir` itself uses, so that the result is
/// right for the shell's environment whatever the host is. A path that starts with `/` is a
/// POSIX path, in which a backslash is an ordinary character of a name.
fn join(dir: &str, parts: &[&str]) -> String {
    let posix = dir.starts_with('/');
    let separator = if !posix && dir.contains('\\') { '\\' } else { '/' };
    let ends: &[char] = if posix { &['/'] } else { &['/', '\\'] };
    let mut path = dir.trim_end_matches(ends).to_owned();
    for part in parts {
        path.push(separator);
        path.push_str(part);
    }
    path
}

fn lookup<'a>(req: &InjectionRequest<'a>, name: &str, ignore_case: bool) -> Option<&'a str> {
    req.env
        .iter()
        .find(|(key, _)| if ignore_case { key.eq_ignore_ascii_case(name) } else { key == name })
        .map(|(_, value)| value.as_str())
}

fn token_env(req: &InjectionRequest<'_>) -> (String, String) {
    (TOKEN_ENV.to_owned(), req.token.as_hex().to_owned())
}

/// Splits arguments that only ask for an interactive and/or login shell (`-i`, `-l`, `-il`,
/// `--login`, `--interactive`) into "is login" and the arguments without the login request.
/// Returns `None` for anything else: such a shell is started as requested.
fn interactive_login_args(args: &[String], long_interactive: bool) -> Option<(bool, Vec<String>)> {
    let mut login = false;
    let mut rest = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--login" => login = true,
            "--interactive" if long_interactive => rest.push(arg.clone()),
            flags
                if flags.len() > 1
                    && flags.starts_with('-')
                    && flags[1..].bytes().all(|b| matches!(b, b'i' | b'l')) =>
            {
                login |= flags.contains('l');
                if flags.contains('i') {
                    rest.push("-i".to_owned());
                }
            }
            _ => return None,
        }
    }
    Some((login, rest))
}

fn bash(req: &InjectionRequest<'_>, dir: &str) -> Option<InjectionPlan> {
    // On Windows a bare `bash` can resolve to `System32\bash.exe`, the WSL launcher, which
    // must never get bash's options. `detect_shell` can tell only when it sees the directory,
    // so a Windows session (its integration directory is a Windows path) needs the resolved
    // path of the program.
    let windows_session = !dir.starts_with('/');
    if windows_session && !req.program.contains(['/', '\\']) {
        return None;
    }
    let (login, rest) = interactive_login_args(req.args, false)?;
    let init_file = join(dir, &["console-init.bash"]);
    // bash wants its long options before the single-letter ones.
    let mut args = vec!["--init-file".to_owned(), init_file.clone()];
    args.extend(rest);
    let mut env = vec![token_env(req)];
    if login {
        env.push(("CONSOLE_BASH_LOGIN".to_owned(), "1".to_owned()));
    }
    Some(InjectionPlan {
        program: req.program.to_owned(),
        args,
        env,
        files: vec![(PathBuf::from(init_file), scripts::bash_init_file().into_bytes())],
        level: IntegrationLevel::Full,
    })
}

fn zsh(req: &InjectionRequest<'_>, dir: &str) -> Option<InjectionPlan> {
    // zsh reads its startup files from ZDOTDIR for login and non-login shells alike, so the
    // arguments stay as they are.
    interactive_login_args(req.args, true)?;
    let zdotdir = join(dir, &["zsh"]);
    let mut env = vec![token_env(req), ("ZDOTDIR".to_owned(), zdotdir.clone())];
    if let Some(user) = lookup(req, "ZDOTDIR", false) {
        env.push(("CONSOLE_USER_ZDOTDIR".to_owned(), user.to_owned()));
    }
    let files = scripts::zsh_dir()
        .into_iter()
        .map(|(name, text)| (PathBuf::from(join(&zdotdir, &[name])), text.into_bytes()))
        .collect();
    Some(InjectionPlan {
        program: req.program.to_owned(),
        args: req.args.to_vec(),
        env,
        files,
        level: IntegrationLevel::Full,
    })
}

/// What `XDG_DATA_DIRS` means when it is unset or empty (XDG Base Directory Specification).
const XDG_DATA_DIRS_DEFAULT: &str = "/usr/local/share:/usr/share";

fn fish(req: &InjectionRequest<'_>, dir: &str) -> Option<InjectionPlan> {
    if dir.contains(':') {
        // XDG_DATA_DIRS is a colon-separated list; such a directory cannot be named in it.
        return None;
    }
    interactive_login_args(req.args, true)?;
    let user = lookup(req, "XDG_DATA_DIRS", false);
    let rest = user.filter(|dirs| !dirs.is_empty()).unwrap_or(XDG_DATA_DIRS_DEFAULT);
    let mut env = vec![
        token_env(req),
        ("XDG_DATA_DIRS".to_owned(), format!("{dir}:{rest}")),
        ("CONSOLE_FISH_INJECT".to_owned(), "1".to_owned()),
    ];
    if let Some(user) = user {
        // The script restores exactly this value; without it, it unsets the variable.
        env.push(("CONSOLE_FISH_XDG_DATA_DIRS".to_owned(), user.to_owned()));
    }
    // The name sorts early among vendor snippets. That does not put it before the user's own
    // snippets if fish reads its directories one after the other (user, system, vendor), which
    // is what is expected and not verified: a user snippet that runs first can start programs
    // that inherit the bootstrap token. The script spends it on its hello (Amendment B).
    let script = join(dir, &["fish", "vendor_conf.d", "000-console.fish"]);
    // fish 4 prints OSC 133 itself (feature `mark-prompt`). Both channels at once would give
    // segmentation a second, unverified shell context (ADR-021), so the native marks are
    // switched off, for this session only, the documented way.
    let mut args = vec!["--features".to_owned(), "no-mark-prompt".to_owned()];
    args.extend(req.args.iter().cloned());
    Some(InjectionPlan {
        program: req.program.to_owned(),
        args,
        env,
        files: vec![(PathBuf::from(script), scripts::fish().into_bytes())],
        level: IntegrationLevel::Full,
    })
}

/// PowerShell startup parameters that leave the session interactive: name, shortest accepted
/// abbreviation, and whether a value follows. PowerShell accepts any unambiguous prefix; an
/// abbreviation that is not listed here simply means "no injection", which is always safe.
const POWERSHELL_PARAMETERS: &[(&str, usize, bool)] = &[
    ("nologo", 3, false),
    ("noprofile", 3, false),
    ("noexit", 3, false),
    ("noprofileloadtime", 10, false),
    ("login", 1, false),
    ("interactive", 1, false),
    ("executionpolicy", 2, true),
    ("ep", 2, true),
    ("workingdirectory", 2, true),
    ("wd", 2, true),
    ("windowstyle", 1, true),
    ("mta", 3, false),
    ("sta", 3, false),
    ("settingsfile", 8, true),
    ("configurationname", 6, true),
    ("custompipename", 6, true),
];

/// Whether `args` contain only parameters from [`POWERSHELL_PARAMETERS`] (with their values).
fn powershell_args_stay_interactive(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix(['-', '/'])) else {
            return false;
        };
        let name = name.to_ascii_lowercase();
        let known = POWERSHELL_PARAMETERS
            .iter()
            .find(|(full, shortest, _)| name.len() >= *shortest && full.starts_with(name.as_str()));
        match known {
            Some((_, _, true)) => {
                if args.next().is_none() {
                    return false;
                }
            }
            Some((_, _, false)) => {}
            None => return false,
        }
    }
    true
}

fn powershell(req: &InjectionRequest<'_>) -> Option<InjectionPlan> {
    if !powershell_args_stay_interactive(req.args) {
        return None;
    }
    // `-Command` takes everything after it, so the bootstrap goes last. It is inline text,
    // which runs under every execution policy including `Restricted` (spec §5.4).
    //
    // PowerShell runs the user's profiles before this text, so a program that a profile
    // starts inherits the bootstrap token. That is what the rekey is for (ADR-008
    // Amendment B): the text spends the token on one hello, and the nonce it announces never
    // existed outside this shell. The launch arguments stay as they are: a variant that
    // started PowerShell with `-NoProfile` and loaded the profiles itself was refused by
    // Microsoft Defender and is withdrawn (`docs/progress/spikes/M1-06-shells.md` §0).
    let mut args = req.args.to_vec();
    args.extend(["-NoExit".to_owned(), "-Command".to_owned(), scripts::powershell_bootstrap()]);
    Some(InjectionPlan {
        program: req.program.to_owned(),
        args,
        env: vec![token_env(req)],
        files: Vec::new(),
        level: IntegrationLevel::Full,
    })
}

fn cmd(req: &InjectionRequest<'_>, dir: &str) -> InjectionPlan {
    let mut plan = InjectionPlan::unchanged(req);
    plan.level = IntegrationLevel::Partial;
    // cmd has no script that could take a token out of the environment and say hello, so it
    // never gets one.
    // A user prompt keeps its text. Markers it already carries (a Windows Terminal setup with
    // OSC 133 and OSC 9;9) are taken out first: Console's own follow, with the `aid` and the
    // prompt-level declaration the session controller relies on, and each boundary is
    // reported once. That is what makes `Partial` true for every cmd plan.
    let text = match lookup(req, "PROMPT", true) {
        Some(user) => strip_cmd_markers(user),
        None => "$P$G".to_owned(),
    };
    let prompt = scripts::CMD_PROMPT.replace("$P$G$e]133;B", &format!("{text}$e]133;B"));
    plan.env.push(("PROMPT".to_owned(), prompt));
    if plan.args.is_empty() {
        // Spec §6.6: the console code page is UTF-8, and a ConPTY session starts in the OEM
        // code page. cmd has no startup file; `/K` runs one command and stays interactive.
        // The command is a batch file and not `chcp 65001>nul` itself, because the PTY
        // adapter passes what follows `/K` to cmd as data: a redirection in an argument would
        // be quoted, not performed.
        let script = join(dir, &["console-init.cmd"]);
        plan.args = vec!["/K".to_owned(), script.clone()];
        plan.files.push((PathBuf::from(script), scripts::cmd_init_file().into_bytes()));
    }
    plan
}

/// Removes OSC 133 and OSC 9;9 sequences from a cmd `PROMPT` value. In a prompt string an
/// OSC is `$e]`, a payload, and `$e\` (or a literal BEL); `$e` may be written `$E`.
///
/// **Best effort.** This is a filter on the text, not a parser of cmd's prompt codes. It does
/// not know that `$$` is a literal dollar sign (so `$$e]133;…` is taken for a sequence), it
/// ends a sequence at the first terminator (so a payload with a sequence inside it leaves
/// its tail behind), and it does not see sequences written with raw ESC bytes instead of
/// `$e`. A prompt it gets wrong keeps working as a prompt; its own markers may then arrive
/// next to Console's. The tests pin these three cases.
fn strip_cmd_markers(prompt: &str) -> String {
    // ASCII lower-casing keeps every byte offset, so offsets found in `lower` index `prompt`.
    let lower = prompt.to_ascii_lowercase();
    let mut text = String::with_capacity(prompt.len());
    let mut at = 0;
    while let Some(offset) = lower[at..].find("$e]") {
        let start = at + offset;
        let payload = start + 3;
        let terminator = [("$e\\", 3), ("\u{7}", 1)]
            .iter()
            .filter_map(|(end, len)| lower[payload..].find(end).map(|offset| (offset, *len)))
            .min();
        let Some((length, terminator)) = terminator else { break };
        let body = &lower[payload..payload + length];
        text.push_str(&prompt[at..start]);
        if !(body.starts_with("133;") || body.starts_with("9;9;")) {
            text.push_str(&prompt[start..payload + length + terminator]);
        }
        at = payload + length + terminator;
    }
    text.push_str(&prompt[at..]);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef";

    fn token() -> BootstrapToken {
        BootstrapToken::from_hex(HEX).expect("valid")
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    fn plan(
        shell: ShellKind,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
        dir: &str,
    ) -> InjectionPlan {
        let token = token();
        let args = strings(args);
        let env = pairs(env);
        plan_injection(&InjectionRequest {
            shell,
            program,
            args: &args,
            env: &env,
            token: &token,
            integration_dir: Path::new(dir),
        })
    }

    fn text(plan: &InjectionPlan, path: &str) -> String {
        let (_, bytes) = plan
            .files
            .iter()
            .find(|(file, _)| file.to_str() == Some(path))
            .unwrap_or_else(|| panic!("no file {path} in {plan:?}"));
        String::from_utf8(bytes.clone()).expect("scripts are UTF-8")
    }

    /// The reserved names a plan may set (documented on [`InjectionPlan::env`]).
    const PLAN_RESERVED: [&str; 5] = [
        TOKEN_ENV,
        "CONSOLE_BASH_LOGIN",
        "CONSOLE_USER_ZDOTDIR",
        "CONSOLE_FISH_INJECT",
        "CONSOLE_FISH_XDG_DATA_DIRS",
    ];

    /// The token is in `env` under its one name, and nowhere else (ADR-008 decision 4 and
    /// Amendment B). A plan never sets a reserved variable beyond the documented ones, and
    /// never the test switch.
    fn assert_nonce_only_in_env(plan: &InjectionPlan) {
        assert!(!plan.program.contains(HEX));
        assert!(plan.args.iter().all(|arg| !arg.contains(HEX)), "token in args");
        for (path, bytes) in &plan.files {
            assert!(!path.to_string_lossy().contains(HEX), "token in a file name");
            assert!(!String::from_utf8_lossy(bytes).contains(HEX), "token in {}", path.display());
        }
        for (name, value) in &plan.env {
            assert_eq!(name == TOKEN_ENV, value.contains(HEX), "{name}");
            assert_eq!(is_reserved_env(name), PLAN_RESERVED.contains(&name.as_str()), "{name}");
            assert_ne!(name, "CONSOLE_NONCE", "the variable of the design before the rekey");
        }
        assert!(!format!("{plan:?}").contains(HEX), "Debug shows the token");
    }

    /// Spec §6.6: which variables a session may inherit. None that Console reserves.
    #[test]
    fn every_console_variable_is_reserved() {
        for name in [
            TOKEN_ENV,
            REKEY_SOURCE_ENV,
            "CONSOLE_NONCE",
            "CONSOLE_SESSION_ID",
            "CONSOLE_CROP_SOCKET",
            "CONSOLE_CROP_TOKEN",
            "CONSOLE_REQUIRE_PINNED_CONPTY",
            "CONSOLE_ALLOW_RELEASE",
            "CONSOLE_BASH_HOOK",
            "CONSOLE_",
            "console_bootstrap_token",
            "Console_Nonce",
        ] {
            assert!(is_reserved_env(name), "{name}");
        }
        for name in [
            "",
            "CONSOLE",
            "CONSOLEX",
            "XCONSOLE_NONCE",
            "PATH",
            "PROMPT",
            "ZDOTDIR",
            "TERM_PROGRAM",
            "__console_nonce",
            "CONSOL\u{c9}_X",
            "\u{e9}CONSOLE_",
        ] {
            assert!(!is_reserved_env(name), "{name}");
        }
        assert!(is_reserved_env(TOKEN_ENV) && TOKEN_ENV != "CONSOLE_NONCE");
    }

    /// A plan for a session that gets no script gets no token.
    #[test]
    fn plans_without_a_script_carry_no_token() {
        let cmd = plan(ShellKind::Cmd, r"C:\Windows\System32\cmd.exe", &[], &[], WIN_DIR);
        let none = plan(ShellKind::Unknown, "/bin/sh", &[], &[], POSIX_DIR);
        let not_interactive = plan(ShellKind::Bash, "/bin/bash", &["-c", "true"], &[], POSIX_DIR);
        for plan in [cmd, none, not_interactive] {
            assert!(plan.env.iter().all(|(name, _)| !is_reserved_env(name)), "{plan:?}");
        }
    }

    fn assert_unchanged(plan: &InjectionPlan, program: &str, args: &[&str]) {
        assert_eq!(plan.program, program);
        assert_eq!(plan.args, strings(args));
        assert_eq!(plan.env, Vec::new());
        assert_eq!(plan.files, Vec::new());
        assert_eq!(plan.level, IntegrationLevel::None);
    }

    const WIN_DIR: &str = r"C:\Users\x\AppData\Local\Console\shell\1";
    const POSIX_DIR: &str = "/home/x/.local/share/console/shell/1";

    #[test]
    fn bash_non_login() {
        let plan = plan(ShellKind::Bash, "/bin/bash", &[], &[], POSIX_DIR);
        let init = "/home/x/.local/share/console/shell/1/console-init.bash";
        assert_eq!(plan.program, "/bin/bash");
        assert_eq!(plan.args, strings(&["--init-file", init]));
        assert_eq!(plan.env, pairs(&[(TOKEN_ENV, HEX)]));
        assert_eq!(plan.files.len(), 1);
        let file = text(&plan, init);
        assert_eq!(file, scripts::bash_init_file());
        assert!(file.contains("\\builtin source ~/.bashrc"));
        assert!(file.contains("__console_precmd"));
        assert_eq!(plan.level, IntegrationLevel::Full);
        assert_nonce_only_in_env(&plan);
    }

    #[test]
    fn git_bash_login_shell_keeps_interactive_and_trades_login_for_a_variable() {
        let program = r"C:\Program Files\Git\bin\bash.exe";
        let plan = plan(ShellKind::Bash, program, &["--login", "-i"], &[], WIN_DIR);
        let init = r"C:\Users\x\AppData\Local\Console\shell\1\console-init.bash";
        assert_eq!(plan.program, program);
        assert_eq!(plan.args, strings(&["--init-file", init, "-i"]));
        assert_eq!(plan.env, pairs(&[(TOKEN_ENV, HEX), ("CONSOLE_BASH_LOGIN", "1")]));
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].0, PathBuf::from(init));
        assert_nonce_only_in_env(&plan);
    }

    #[test]
    fn bash_login_spellings() {
        for (args, expected) in [
            (&["-l"][..], &[][..]),
            (&["--login"], &[]),
            (&["-il"], &["-i"]),
            (&["-li"], &["-i"]),
            (&["-i", "-l"], &["-i"]),
            (&["-l", "-i"], &["-i"]),
        ] {
            let plan = plan(ShellKind::Bash, "bash", args, &[], POSIX_DIR);
            assert_eq!(
                plan.args[..2],
                strings(&["--init-file", &join(POSIX_DIR, &["console-init.bash"])])
            );
            assert_eq!(plan.args[2..], strings(expected), "{args:?}");
            assert!(plan.env.contains(&("CONSOLE_BASH_LOGIN".to_owned(), "1".to_owned())));
        }
        let plan = plan(ShellKind::Bash, "bash", &["-i"], &[], POSIX_DIR);
        assert_eq!(plan.args[2..], strings(&["-i"]));
        assert_eq!(plan.env, pairs(&[(TOKEN_ENV, HEX)]));
    }

    #[test]
    fn shells_with_other_arguments_start_exactly_as_requested() {
        let cases: &[(ShellKind, &str, &[&str])] = &[
            (ShellKind::Bash, "bash", &["-c", "echo hi"]),
            (ShellKind::Bash, "bash", &["script.sh"]),
            (ShellKind::Bash, "bash", &["--norc"]),
            (ShellKind::Bash, "bash", &["--rcfile", "/tmp/rc"]),
            (ShellKind::Bash, "bash", &["--posix"]),
            (ShellKind::Bash, "bash", &["-"]),
            (ShellKind::Bash, "bash", &["-x"]),
            (ShellKind::Zsh, "zsh", &["-c", "echo hi"]),
            (ShellKind::Zsh, "zsh", &["-f"]),
            (ShellKind::Fish, "fish", &["-c", "echo hi"]),
            (ShellKind::Fish, "fish", &["--no-config"]),
            (ShellKind::Pwsh, "pwsh", &["-Command", "Get-Date"]),
            (ShellKind::Pwsh, "pwsh", &["-c", "Get-Date"]),
            (ShellKind::Pwsh, "pwsh", &["-File", "x.ps1"]),
            (ShellKind::Pwsh, "pwsh", &["-f", "x.ps1"]),
            (ShellKind::Pwsh, "pwsh", &["-EncodedCommand", "RwBlAHQALQBEAGEAdABlAA=="]),
            (ShellKind::Pwsh, "pwsh", &["-e", "RwBlAHQALQBEAGEAdABlAA=="]),
            (ShellKind::Pwsh, "pwsh", &["-ec", "RwBlAHQALQBEAGEAdABlAA=="]),
            (ShellKind::Pwsh, "pwsh", &["-NonInteractive"]),
            (ShellKind::Pwsh, "pwsh", &["-noni"]),
            (ShellKind::Pwsh, "pwsh", &["-Version"]),
            (ShellKind::Pwsh, "pwsh", &["-?"]),
            (ShellKind::Pwsh, "pwsh", &["script.ps1"]),
            (ShellKind::Pwsh, "pwsh", &["-"]),
            (ShellKind::Pwsh, "pwsh", &["-NoLogo", "-ExecutionPolicy"]),
            (ShellKind::WindowsPowerShell, "powershell.exe", &["-Command", "-"]),
            (ShellKind::WindowsPowerShell, "powershell.exe", &["/c", "dir"]),
            (ShellKind::Unknown, "/bin/sh", &[]),
            (ShellKind::Unknown, "nu", &["-i"]),
        ];
        for (shell, program, args) in cases {
            let plan = plan(*shell, program, args, &[], POSIX_DIR);
            assert_unchanged(&plan, program, args);
            assert_nonce_only_in_env(&plan);
        }
    }

    /// A relative integration directory is refused for every shell, the same way (Spike A
    /// finding 4: PowerShell used to get a plan whose files the runtime could not place).
    #[test]
    fn a_relative_or_non_utf8_integration_dir_means_no_injection() {
        for dir in ["", "scripts", "./scripts", ".\\scripts", "C:scripts", "C:", "~/scripts"] {
            for shell in [ShellKind::Bash, ShellKind::Zsh, ShellKind::Fish] {
                assert_unchanged(&plan(shell, "shell", &["-i"], &[], dir), "shell", &["-i"]);
            }
            // PowerShell and cmd too, although their plans need no file (PowerShell) or only
            // an optional one (cmd's start-up batch file): no token, no `PROMPT`, no switch.
            for (shell, program, args) in [
                (ShellKind::Pwsh, "pwsh.exe", &[][..]),
                (ShellKind::Pwsh, "pwsh.exe", &["-NoLogo"][..]),
                (ShellKind::WindowsPowerShell, "powershell.exe", &[][..]),
                (ShellKind::Cmd, "cmd.exe", &[][..]),
                (ShellKind::Cmd, "cmd.exe", &["/Q"][..]),
            ] {
                let refused = plan(shell, program, args, &[("PROMPT", "$P$G")], dir);
                assert_unchanged(&refused, program, args);
                assert_nonce_only_in_env(&refused);
            }
        }
        // fish cannot have a colon in an XDG_DATA_DIRS entry.
        assert_unchanged(&plan(ShellKind::Fish, "fish", &[], &[], "C:/x"), "fish", &[]);
        // The same shells with an absolute directory, in either syntax, are planned.
        for dir in [WIN_DIR, "C:/Users/x/console", POSIX_DIR, r"\\server\share\console"] {
            assert_eq!(plan(ShellKind::Pwsh, "pwsh", &[], &[], dir).level, IntegrationLevel::Full);
            let cmd = plan(ShellKind::Cmd, "cmd", &[], &[], dir);
            assert_eq!(cmd.level, IntegrationLevel::Partial, "{dir}");
        }
    }

    #[test]
    fn paths_use_the_separator_of_the_integration_dir() {
        assert_eq!(join(r"C:\a\b", &["c", "d"]), r"C:\a\b\c\d");
        assert_eq!(join(r"C:\a\b\", &["c"]), r"C:\a\b\c");
        assert_eq!(join("C:/a/b", &["c"]), "C:/a/b/c");
        assert_eq!(join("/a/b/", &["c", "d"]), "/a/b/c/d");
        assert_eq!(join("/", &["c"]), "/c");
        assert_eq!(join(r"\\server\share\x", &["c"]), r"\\server\share\x\c");
    }

    #[test]
    fn zsh_wrapper_zdotdir() {
        let plan = plan(ShellKind::Zsh, "/usr/bin/zsh", &["-l"], &[("HOME", "/home/x")], POSIX_DIR);
        let zdotdir = "/home/x/.local/share/console/shell/1/zsh";
        assert_eq!(plan.program, "/usr/bin/zsh");
        assert_eq!(plan.args, strings(&["-l"]));
        assert_eq!(plan.env, pairs(&[(TOKEN_ENV, HEX), ("ZDOTDIR", zdotdir)]));
        let names: Vec<String> =
            plan.files.iter().map(|(path, _)| path.to_string_lossy().into_owned()).collect();
        assert_eq!(
            names,
            [".zshenv", ".zprofile", ".zshrc", ".zlogin", "console.zsh"]
                .map(|name| format!("{zdotdir}/{name}"))
        );
        for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
            let shim = text(&plan, &format!("{zdotdir}/{name}"));
            assert!(
                shim.contains(&format!("source \"${{ZDOTDIR:-$HOME}}/{name}\"")),
                "{name} chains to the user's {name}"
            );
        }
        assert!(text(&plan, &format!("{zdotdir}/.zshrc")).contains("console.zsh"));
        assert_eq!(plan.level, IntegrationLevel::Full);
        assert_nonce_only_in_env(&plan);
    }

    #[test]
    fn zsh_chains_to_the_users_zdotdir() {
        let env = [("ZDOTDIR", "/home/x/.config/zsh")];
        let plan = plan(ShellKind::Zsh, "zsh", &[], &env, POSIX_DIR);
        assert_eq!(
            plan.env,
            pairs(&[
                (TOKEN_ENV, HEX),
                ("ZDOTDIR", "/home/x/.local/share/console/shell/1/zsh"),
                ("CONSOLE_USER_ZDOTDIR", "/home/x/.config/zsh"),
            ])
        );
        assert_nonce_only_in_env(&plan);
    }

    #[test]
    fn fish_vendor_snippet() {
        let plan = plan(ShellKind::Fish, "/usr/bin/fish", &["-i"], &[], POSIX_DIR);
        assert_eq!(plan.program, "/usr/bin/fish");
        assert_eq!(plan.args, strings(&["--features", "no-mark-prompt", "-i"]));
        assert_eq!(
            plan.env,
            pairs(&[
                (TOKEN_ENV, HEX),
                (
                    "XDG_DATA_DIRS",
                    "/home/x/.local/share/console/shell/1:/usr/local/share:/usr/share"
                ),
                ("CONSOLE_FISH_INJECT", "1"),
            ])
        );
        let script = "/home/x/.local/share/console/shell/1/fish/vendor_conf.d/000-console.fish";
        assert_eq!(plan.files.len(), 1);
        assert_eq!(text(&plan, script), scripts::fish());
        assert_eq!(plan.level, IntegrationLevel::Full);
        assert_nonce_only_in_env(&plan);
    }

    #[test]
    fn fish_keeps_the_users_xdg_data_dirs() {
        let env = [("XDG_DATA_DIRS", "/opt/share:/usr/share")];
        let plan1 = plan(ShellKind::Fish, "fish", &[], &env, POSIX_DIR);
        assert_eq!(
            plan1.env,
            pairs(&[
                (TOKEN_ENV, HEX),
                ("XDG_DATA_DIRS", "/home/x/.local/share/console/shell/1:/opt/share:/usr/share"),
                ("CONSOLE_FISH_INJECT", "1"),
                ("CONSOLE_FISH_XDG_DATA_DIRS", "/opt/share:/usr/share"),
            ])
        );
        // Set but empty means "the default" to fish, and is restored as it was.
        let plan2 = plan(ShellKind::Fish, "fish", &[], &[("XDG_DATA_DIRS", "")], POSIX_DIR);
        assert_eq!(
            plan2.env[1..],
            pairs(&[
                (
                    "XDG_DATA_DIRS",
                    "/home/x/.local/share/console/shell/1:/usr/local/share:/usr/share"
                ),
                ("CONSOLE_FISH_INJECT", "1"),
                ("CONSOLE_FISH_XDG_DATA_DIRS", ""),
            ])
        );
    }

    #[test]
    fn powershell_appends_the_inline_bootstrap_and_writes_no_file() {
        for (shell, program) in [
            (ShellKind::Pwsh, r"C:\Program Files\PowerShell\7\pwsh.exe"),
            (
                ShellKind::WindowsPowerShell,
                r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
            ),
            (ShellKind::Pwsh, "/usr/bin/pwsh"),
        ] {
            let plan = plan(shell, program, &[], &[], WIN_DIR);
            assert_eq!(plan.program, program);
            assert_eq!(
                plan.args,
                vec!["-NoExit".to_owned(), "-Command".to_owned(), scripts::powershell_bootstrap()]
            );
            assert_eq!(plan.env, pairs(&[(TOKEN_ENV, HEX)]));
            assert_eq!(plan.files, Vec::new(), "PowerShell gets inline text, never a file");
            assert_eq!(plan.level, IntegrationLevel::Full);
            assert_nonce_only_in_env(&plan);
        }
    }

    #[test]
    fn powershell_keeps_user_arguments_in_front_and_never_adds_a_policy() {
        let cases: &[&[&str]] = &[
            &["-NoLogo"],
            &["-nol", "-nop"],
            &["-NoProfile", "-NoLogo"],
            &["-ExecutionPolicy", "Restricted"],
            &["-ex", "Bypass", "-NoLogo"],
            &["-ep", "RemoteSigned"],
            &["-WorkingDirectory", r"C:\src"],
            &["-wd", "~"],
            &["-NoExit"],
            &["-Login"],
            &["-l", "-i"],
            &["--nologo"],
            &["/NoLogo"],
            &["-STA", "-WindowStyle", "Normal"],
            &["-SettingsFile", r"C:\x\s.json", "-ConfigurationName", "x"],
        ];
        for args in cases {
            let plan = plan(ShellKind::Pwsh, "pwsh.exe", args, &[], WIN_DIR);
            assert_eq!(plan.level, IntegrationLevel::Full, "{args:?}");
            let (user, ours) = plan.args.split_at(args.len());
            assert_eq!(user, strings(args), "user arguments are preserved, in order");
            assert_eq!(ours[..2], strings(&["-NoExit", "-Command"]));
            assert_eq!(ours[2], scripts::powershell_bootstrap());
            assert_eq!(ours.len(), 3);
            assert_nonce_only_in_env(&plan);
        }
        // With no user arguments, the plan itself names no policy and no profile switch.
        let plan = plan(ShellKind::WindowsPowerShell, "powershell.exe", &[], &[], WIN_DIR);
        for arg in &plan.args[..2] {
            let lower = arg.to_ascii_lowercase();
            assert!(!lower.contains("executionpolicy") && !lower.contains("noprofile"));
        }
    }

    #[test]
    fn cmd_gets_the_prompt_and_no_nonce() {
        let program = r"C:\Windows\System32\cmd.exe";
        let plan1 = plan(ShellKind::Cmd, program, &[], &[], WIN_DIR);
        assert_eq!(plan1.program, program);
        // The code page is switched by a batch file: the PTY adapter passes what follows `/K`
        // to cmd as data, one argument each, so a `chcp 65001>nul` argument would not run.
        let script = r"C:\Users\x\AppData\Local\Console\shell\1\console-init.cmd";
        assert_eq!(plan1.args, strings(&["/K", script]));
        assert_eq!(plan1.env, pairs(&[("PROMPT", scripts::CMD_PROMPT)]));
        assert_eq!(plan1.files.len(), 1);
        assert_eq!(text(&plan1, script), "@chcp 65001>nul\r\n");
        assert_eq!(plan1.level, IntegrationLevel::Partial);
        assert_nonce_only_in_env(&plan1);

        // Without a usable directory there is no plan at all, not even the markers (see
        // `a_relative_or_non_utf8_integration_dir_means_no_injection`).
        assert_unchanged(&plan(ShellKind::Cmd, program, &[], &[], ""), program, &[]);

        // The user's arguments are kept as they are.
        let plan2 = plan(ShellKind::Cmd, program, &["/D", "/K", "echo hi"], &[], WIN_DIR);
        assert_eq!(plan2.args, strings(&["/D", "/K", "echo hi"]));
        assert_eq!(plan2.env, pairs(&[("PROMPT", scripts::CMD_PROMPT)]));
        assert_eq!(plan2.files, Vec::new());
        assert_eq!(plan2.level, IntegrationLevel::Partial);
    }

    #[test]
    fn cmd_wraps_the_users_prompt() {
        let plan1 = plan(ShellKind::Cmd, "cmd.exe", &[], &[("Prompt", "$T $P$G")], WIN_DIR);
        assert_eq!(
            plan1.env,
            pairs(&[(
                "PROMPT",
                r"$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$T $P$G$e]133;B;aid$Qcmd;level$Qprompt$e\"
            )])
        );
        // A prompt that already carries markers (Console's own, or a Windows Terminal setup
        // without `aid` and without the prompt-level declaration) gets them replaced, not
        // doubled: `Partial` then means the same for every cmd session.
        let env = [("PROMPT", scripts::CMD_PROMPT)];
        let plan2 = plan(ShellKind::Cmd, "cmd.exe", &[], &env, WIN_DIR);
        assert_eq!(plan2.env, pairs(&[("PROMPT", scripts::CMD_PROMPT)]));
        assert_eq!(plan2.level, IntegrationLevel::Partial);

        let windows_terminal = r"$e]133;D$e\$e]133;A$e\$E]9;9;$P$E\$e[32m$P$e[0m$G$e]133;B$e\";
        let plan3 = plan(ShellKind::Cmd, "cmd.exe", &[], &[("PROMPT", windows_terminal)], WIN_DIR);
        assert_eq!(
            plan3.env,
            pairs(&[(
                "PROMPT",
                r"$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$e[32m$P$e[0m$G$e]133;B;aid$Qcmd;level$Qprompt$e\"
            )])
        );
    }

    #[test]
    fn cmd_prompt_markers_are_stripped_and_everything_else_is_kept() {
        for (prompt, expected) in [
            ("$P$G", "$P$G"),
            ("", ""),
            (r"$e]133;A$e\$P$G", "$P$G"),
            (r"$E]133;A;aid$Qx$E\$P$G$e]133;B$e\ ", "$P$G "),
            ("$e]9;9;$P\u{7}$P$G", "$P$G"),
            // Other sequences stay: a title (OSC 0), colours (CSI).
            (r"$e]0;$P$e\$e[1m$P$e[0m$G", r"$e]0;$P$e\$e[1m$P$e[0m$G"),
            // An OSC that never ends is not touched.
            ("$e]133;A$P$G", "$e]133;A$P$G"),
            ("é$e]133;A$e\\日本$G", "é日本$G"),
        ] {
            assert_eq!(strip_cmd_markers(prompt), expected, "{prompt:?}");
        }
    }

    /// The limits of the filter, pinned as they are today (best effort, see the function).
    #[test]
    fn cmd_prompt_marker_stripping_is_a_text_filter_with_known_limits() {
        // `$$` is a literal dollar sign in a prompt, so this prompt shows the text
        // `$e]133;A`. The filter takes it for a sequence and removes it.
        assert_eq!(strip_cmd_markers(r"$$e]133;A$e\$P$G"), "$$P$G");
        // A sequence inside a payload: the outer one ends at the first terminator, and the
        // rest of it stays behind.
        assert_eq!(strip_cmd_markers(r"$e]133;A;x$Q$e]9;9;$P$e\rest$e\$P$G"), r"rest$e\$P$G");
        // Raw ESC bytes instead of `$e`: not recognised, so the user's markers stay, next to
        // Console's.
        let raw = "\u{1b}]133;A\u{1b}\\$P$G";
        assert_eq!(strip_cmd_markers(raw), raw);
    }

    /// On Windows a bare `bash` may be the WSL launcher: a Windows session is planned only
    /// for a program with a directory.
    #[test]
    fn bash_without_a_directory_is_not_injected_in_a_windows_session() {
        for program in ["bash", "bash.exe", "BASH.EXE"] {
            assert_unchanged(
                &plan(ShellKind::Bash, program, &["-i"], &[], WIN_DIR),
                program,
                &["-i"],
            );
        }
        // With a directory it is, and so is a bare name in a
        // POSIX session, where `bash` on PATH is bash.
        for program in [r"C:\Program Files\Git\bin\bash.exe", "C:/msys64/usr/bin/bash.exe"] {
            let plan = plan(ShellKind::Bash, program, &["-i"], &[], WIN_DIR);
            assert_eq!(plan.level, IntegrationLevel::Full, "{program}");
        }
        assert_eq!(
            plan(ShellKind::Bash, "bash", &[], &[], POSIX_DIR).level,
            IntegrationLevel::Full
        );
    }

    #[test]
    fn every_planned_file_is_below_the_integration_dir() {
        for dir in [WIN_DIR, POSIX_DIR] {
            for shell in [
                ShellKind::Bash,
                ShellKind::Zsh,
                ShellKind::Fish,
                ShellKind::Pwsh,
                ShellKind::WindowsPowerShell,
                ShellKind::Cmd,
                ShellKind::Unknown,
            ] {
                let program = if dir == WIN_DIR { r"C:\shells\shell.exe" } else { "shell" };
                let plan = plan(shell, program, &[], &[], dir);
                if !matches!(
                    shell,
                    ShellKind::Pwsh | ShellKind::WindowsPowerShell | ShellKind::Unknown
                ) && !(shell == ShellKind::Fish && dir == WIN_DIR)
                {
                    assert!(!plan.files.is_empty(), "{shell:?} in {dir} plans a file");
                }
                for (path, bytes) in &plan.files {
                    let path = path.to_str().expect("UTF-8");
                    let rest =
                        path.strip_prefix(dir).unwrap_or_else(|| panic!("{path} is outside {dir}"));
                    assert!(rest.starts_with(['/', '\\']), "{path}");
                    assert!(!rest.contains(".."), "{path}");
                    // LF everywhere, except the one batch file, which cmd wants with CR LF.
                    assert_eq!(bytes.contains(&b'\r'), path.ends_with(".cmd"), "{path}");
                }
            }
        }
    }

    /// A directory with every character a shell or `cmd.exe` gives a meaning to. The plan
    /// passes it on as data, unchanged: one argument, one variable value, one file path. It
    /// is the PTY adapter's job to quote arguments (the live tests start bash and cmd from
    /// such a directory).
    #[test]
    fn a_hostile_integration_dir_is_passed_on_verbatim() {
        let windows = r"C:\Users\it &%TEMP%!x$y 'q' (z);=,^ é日本";
        let posix = "/home/x y/it &%s!$(z) `w` 'q' \"d\" \\ é日本";

        let bash_plan = plan(ShellKind::Bash, r"D:\Git\bin\bash.exe", &["-i"], &[], windows);
        let init = format!(r"{windows}\console-init.bash");
        assert_eq!(bash_plan.args, strings(&["--init-file", &init, "-i"]));
        assert_eq!(bash_plan.files[0].0, PathBuf::from(&init));

        let bash_plan = plan(ShellKind::Bash, "bash", &[], &[], posix);
        let init = format!("{posix}/console-init.bash");
        assert_eq!(bash_plan.args, strings(&["--init-file", &init]));
        assert_eq!(bash_plan.files[0].0, PathBuf::from(&init));

        let zsh_plan = plan(ShellKind::Zsh, "zsh", &[], &[], posix);
        assert_eq!(zsh_plan.env[1], ("ZDOTDIR".to_owned(), format!("{posix}/zsh")));
        assert_eq!(zsh_plan.files[0].0, PathBuf::from(format!("{posix}/zsh/.zshenv")));
        // The shims never spell the directory out: they take it from ZDOTDIR, quoted.
        for (_, bytes) in &zsh_plan.files {
            assert!(!String::from_utf8_lossy(bytes).contains("it &%s"));
        }

        let fish_plan = plan(ShellKind::Fish, "fish", &[], &[], posix);
        assert_eq!(
            fish_plan.env[1],
            ("XDG_DATA_DIRS".to_owned(), format!("{posix}:/usr/local/share:/usr/share"))
        );
        assert_eq!(
            fish_plan.files[0].0,
            PathBuf::from(format!("{posix}/fish/vendor_conf.d/000-console.fish"))
        );

        let cmd_plan = plan(ShellKind::Cmd, "cmd.exe", &[], &[], windows);
        let script = format!(r"{windows}\console-init.cmd");
        assert_eq!(cmd_plan.args, strings(&["/K", &script]));
        assert_eq!(cmd_plan.files[0].0, PathBuf::from(&script));
        // The batch file does not name its own directory either.
        assert_eq!(text(&cmd_plan, &script), "@chcp 65001>nul\r\n");

        // PowerShell needs no directory: nothing of it reaches the plan.
        let pwsh_plan = plan(ShellKind::Pwsh, "pwsh.exe", &[], &[], windows);
        assert!(pwsh_plan.args.iter().all(|arg| !arg.contains("it &")));
        assert_eq!(pwsh_plan.files, Vec::new());
    }

    #[test]
    fn plans_are_deterministic_apart_from_the_nonce() {
        let a = plan(ShellKind::Bash, "bash", &["-l"], &[], POSIX_DIR);
        let b = plan(ShellKind::Bash, "bash", &["-l"], &[], POSIX_DIR);
        assert_eq!(a, b);
    }
}
