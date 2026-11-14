//! Starting a session's program: environment, shell integration, spawn, and the single plain
//! fallback (spec §5.4 "Injection", §6.6, ADR-008 with Amendment B).
//!
//! # What this module never does
//!
//! It never builds or alters a shell command line. An integrated launch uses the program,
//! arguments, and variables of `console_shell::plan_injection` unchanged; the fallback uses
//! the program and arguments of the launch specification unchanged. There is no third form.
//!
//! # The environment of a session (spec §6.6)
//!
//! 1. The user's login environment as of now ([`LoginEnvSource`]; on Windows rebuilt from
//!    the registry, never the daemon's own block).
//! 2. **Without every `CONSOLE_*` variable** (compared without regard to case where the
//!    platform does). A session inherits none of them, whatever they are: the daemon's own
//!    settings, another session's identity or CROP endpoint, a secret of the session the
//!    daemon itself was started from. What a session gets under that prefix is set for it:
//! 3. `TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, and `CONSOLE_SESSION_ID`
//!    (`console_platform::procenv::session_environment`);
//! 4. the launch specification's overrides, in order (the user's explicit choice);
//! 5. for an integrated launch only, the injection plan's variables, which win over
//!    everything: the session's secret and the shell-specific hooks. They exist in the child's
//!    initial environment and nowhere else: not in a log, not in [`SessionInfo`], and not in
//!    the environment of the plain fallback.
//!
//! [`SessionInfo`]: super::SessionInfo

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use console_domain::{EnvPath, ExecEnv, TerminalSessionId};
use console_platform::fs::{create_private_dir_all, write_atomic};
use console_platform::procenv::{
    EnvBlock, EnvError, LoginEnv, NameCase, SessionIdentity, session_environment,
};
use console_pty::{PtyError, PtySize, SpawnSpec};
use console_shell::{InjectionRequest, IntegrationLevel, Nonce, detect_shell, plan_injection};

use super::engine::{IntegratedLaunch, SessionVerifier, VerifierFactory};
use super::pty::{PtyHost, SpawnedPty, refused_by_os};
use super::types::{FailureReason, LaunchPath, PlainReason, SessionConfig};

/// Prefix of the variables no session inherits (see the module documentation).
pub const RESERVED_ENV_PREFIX: &str = "CONSOLE_";

/// Where a session's login environment comes from (spec §6.6 "Environment"). The daemon
/// passes one `console_platform::procenv::LoginEnv`; it is asked at every spawn.
pub trait LoginEnvSource: Send + Sync + 'static {
    /// The user's login environment as of now.
    fn current(&self) -> Result<EnvBlock, EnvError>;
}

impl LoginEnvSource for LoginEnv {
    fn current(&self) -> Result<EnvBlock, EnvError> {
        LoginEnv::current(self)
    }
}

/// What a launch needs from the runtime.
pub(crate) struct LaunchDeps<'a> {
    pub pty: &'a dyn PtyHost,
    pub login_env: &'a dyn LoginEnvSource,
    pub verifier: &'a dyn VerifierFactory,
    pub console_version: &'a str,
}

/// A started program.
pub(crate) struct Launched {
    pub pty: SpawnedPty,
    pub path: LaunchPath,
    /// The verifier of an integrated launch; `None` rejects everything.
    pub verifier: Option<Box<dyn SessionVerifier>>,
}

/// A program that could not be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaunchFailure {
    pub reason: FailureReason,
    /// The last way that was tried, if a spawn was attempted at all.
    pub path: Option<LaunchPath>,
}

impl LaunchFailure {
    fn before_spawn(reason: FailureReason) -> LaunchFailure {
        LaunchFailure { reason, path: None }
    }
}

/// Whether `name` is a variable no session inherits, under the block's comparison rule.
fn is_reserved(name: &OsStr, case: NameCase) -> bool {
    let name = name.as_encoded_bytes();
    let prefix = RESERVED_ENV_PREFIX.as_bytes();
    name.get(..prefix.len()).is_some_and(|start| match case {
        NameCase::Sensitive => start == prefix,
        NameCase::Insensitive => start.eq_ignore_ascii_case(prefix),
    })
}

/// The environment of a session before the injection plan's variables (steps 1 to 4 of the
/// module documentation).
pub(crate) fn session_env(
    login: &EnvBlock,
    session: TerminalSessionId,
    console_version: &str,
    overrides: &[(String, String)],
) -> Result<EnvBlock, FailureReason> {
    let mut inherited = EnvBlock::new(login.case());
    for (name, value) in login.iter() {
        if !is_reserved(name, login.case()) {
            inherited.set(name, value);
        }
    }
    let session_id = session.to_string();
    let identity = SessionIdentity { session_id: &session_id, console_version };
    session_environment(inherited, &identity, overrides).map_err(|error| {
        // The error names the variable (cut at 64 characters, never its value).
        tracing::warn!(session = %session, error = %error, "invalid environment override");
        FailureReason::InvalidEnvironment
    })
}

/// The first of `USERPROFILE` and `HOME` that names a directory: where a session starts when
/// its launch specification names no working directory.
fn home_dir(env: &EnvBlock) -> Option<PathBuf> {
    ["USERPROFILE", "HOME"]
        .into_iter()
        .filter_map(|name| env.get(name))
        .map(PathBuf::from)
        .find(|path| path.is_absolute() && path.is_dir())
}

/// Writes the injection plan's files, each below `dir` and nowhere else (ADR-008
/// decision 5). A file that is there with the same bytes is left alone, so that a running
/// shell never sees its script change; anything else is replaced atomically.
pub(crate) fn write_plan_files(dir: &Path, files: &[(PathBuf, Vec<u8>)]) -> Result<(), ()> {
    if !dir.is_absolute() {
        return Err(());
    }
    for (path, _) in files {
        let inside = path.strip_prefix(dir).is_ok_and(|rest| {
            rest.file_name().is_some()
                && rest.components().all(|part| matches!(part, Component::Normal(_)))
        });
        if !inside {
            // A defect in the plan, not a condition to work around: nothing is written.
            tracing::error!("an integration file is not below the integration directory");
            return Err(());
        }
    }
    for (path, bytes) in files {
        if std::fs::read(path).is_ok_and(|existing| existing == *bytes) {
            continue;
        }
        let written = path
            .parent()
            .map_or(Ok(()), create_private_dir_all)
            .and_then(|()| write_atomic(path, bytes));
        if let Err(error) = written {
            tracing::warn!(kind = ?error.kind(), "an integration file could not be written");
            return Err(());
        }
    }
    Ok(())
}

/// Maps a spawn error to the session's failure reason (spec §6.2 "typed reasons").
pub(crate) fn failure_reason(error: &PtyError) -> FailureReason {
    if refused_by_os(error) {
        return FailureReason::RefusedBySecuritySoftware;
    }
    match error {
        PtyError::BackendUnavailable(_) => FailureReason::PtyUnavailable,
        PtyError::ProgramNotAbsolute(_) => FailureReason::ProgramNotAbsolute,
        PtyError::ProgramNotFound(_) => FailureReason::ProgramNotFound,
        PtyError::CwdNotFound(_) => FailureReason::CwdNotFound,
        PtyError::BatchScript(_) => FailureReason::BatchScript,
        PtyError::InvalidArgument(_) => FailureReason::InvalidArgument,
        _ => FailureReason::SpawnFailed,
    }
}

fn os_strings(items: &[String]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

/// Starts the program of `config` at `size` (already clamped): with shell integration when
/// there is one for it, and exactly once more without when the operating system refuses the
/// integrated launch (ADR-008 Amendment B). Runs on the session's worker thread.
pub(crate) fn launch(
    config: &SessionConfig,
    size: (u16, u16),
    deps: &LaunchDeps<'_>,
) -> Result<Launched, LaunchFailure> {
    let spec = &config.launch;
    if spec.env != ExecEnv::Host {
        return Err(LaunchFailure::before_spawn(FailureReason::UnsupportedEnvironment));
    }
    if !Path::new(&spec.program).is_absolute() {
        return Err(LaunchFailure::before_spawn(FailureReason::ProgramNotAbsolute));
    }

    let login = deps.login_env.current().unwrap_or_else(|error| {
        // The documented fallback of `LoginEnv::current`. The error names no value.
        tracing::warn!(
            session = %config.id,
            error = %error,
            "login environment unavailable; starting from the daemon's environment"
        );
        EnvBlock::from_process()
    });
    let base = session_env(&login, config.id, deps.console_version, &spec.env_overrides)
        .map_err(LaunchFailure::before_spawn)?;

    let cwd = match &spec.cwd {
        Some(EnvPath::Host(path)) => Some(path.clone()),
        Some(EnvPath::Wsl { .. }) => {
            return Err(LaunchFailure::before_spawn(FailureReason::UnsupportedEnvironment));
        }
        None => home_dir(&base),
    };
    let size = PtySize::new(size.0, size.1);
    let plain = SpawnSpec {
        program: OsString::from(&spec.program),
        args: os_strings(&spec.args),
        cwd: cwd.clone(),
        env: base.to_vec(),
        size,
    };
    let spawn_plain = |reason: PlainReason| {
        let path = LaunchPath::Plain(reason);
        match deps.pty.spawn(&plain) {
            Ok(pty) => Ok(Launched { pty, path, verifier: None }),
            Err(error) => Err(LaunchFailure { reason: failure_reason(&error), path: Some(path) }),
        }
    };

    // The plan: what to start instead, and what to put into the environment and on disk.
    let Ok(token) = Nonce::generate() else {
        tracing::warn!(session = %config.id, "no random source; starting without integration");
        return spawn_plain(PlainReason::NotPrepared);
    };
    let visible_env: Vec<(String, String)> = base
        .iter()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value.to_str()?.to_owned())))
        .collect();
    let plan = plan_injection(&InjectionRequest {
        shell: detect_shell(&spec.program),
        program: &spec.program,
        args: &spec.args,
        env: &visible_env,
        nonce: &token,
        integration_dir: &config.integration_dir,
    });
    if plan.level == IntegrationLevel::None {
        return spawn_plain(PlainReason::NotAvailable);
    }
    if write_plan_files(&config.integration_dir, &plan.files).is_err() {
        tracing::warn!(session = %config.id, "integration not prepared; starting without it");
        return spawn_plain(PlainReason::NotPrepared);
    }

    let mut env = base.clone();
    for (name, value) in &plan.env {
        env.set(name, value);
    }
    let integrated = SpawnSpec {
        program: OsString::from(&plan.program),
        args: os_strings(&plan.args),
        cwd,
        env: env.to_vec(),
        size,
    };
    match deps.pty.spawn(&integrated) {
        Ok(pty) => {
            let verifier = deps.verifier.verifier(&IntegratedLaunch {
                session: config.id,
                token: &token,
                pid: pty.control.pid(),
                level: plan.level,
            });
            Ok(Launched { pty, path: LaunchPath::Integrated(plan.level), verifier: Some(verifier) })
        }
        Err(error) if refused_by_os(&error) => {
            // ADR-008 Amendment B: stop at the first refusal, try no variant of the
            // integrated launch, and start the program once as the user asked for it.
            tracing::warn!(
                session = %config.id,
                "the integrated launch was refused (access is denied); starting once without \
                 shell integration"
            );
            spawn_plain(PlainReason::RefusedBySecuritySoftware)
        }
        Err(error) => Err(LaunchFailure {
            reason: failure_reason(&error),
            path: Some(LaunchPath::Integrated(plan.level)),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(case: NameCase, vars: &[(&str, &str)]) -> EnvBlock {
        let mut block = EnvBlock::new(case);
        for (name, value) in vars {
            block.set(*name, *value);
        }
        block
    }

    #[test]
    fn a_session_inherits_no_console_variable() {
        let login = block(
            NameCase::Sensitive,
            &[
                ("PATH", "/bin"),
                ("CONSOLE_FOO", "1"),
                ("CONSOLE_NONCE", "0123"),
                ("CONSOLE_BOOTSTRAP_TOKEN", "0123"),
                ("CONSOLE_SESSION_ID", "the daemon's own session"),
                ("CONSOLE_CROP_TOKEN", "x"),
                ("CONSOLE_INTERNAL_KEY", "x"),
                ("CONSOLE_", "x"),
                ("CONSOLEX", "kept: not the prefix"),
                ("console_lower", "kept: another name where case matters"),
                ("MY_CONSOLE_FOO", "kept"),
            ],
        );
        let id = TerminalSessionId::new();
        let env = session_env(&login, id, "9.9", &[]).expect("valid");
        let console: Vec<String> = env
            .iter()
            .filter_map(|(name, _)| name.to_str())
            .filter(|name| name.to_ascii_uppercase().starts_with("CONSOLE"))
            .map(str::to_owned)
            .collect();
        assert_eq!(console, ["CONSOLEX", "CONSOLE_SESSION_ID", "console_lower"]);
        assert_eq!(env.get("CONSOLE_SESSION_ID"), Some(OsStr::new(&id.to_string())));
        assert_eq!(env.get("MY_CONSOLE_FOO"), Some(OsStr::new("kept")));
        assert_eq!(env.get("PATH"), Some(OsStr::new("/bin")));
        assert_eq!(env.get("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(env.get("TERM_PROGRAM_VERSION"), Some(OsStr::new("9.9")));
    }

    #[test]
    fn the_filter_ignores_case_where_the_platform_does() {
        let login = block(
            NameCase::Insensitive,
            &[("Console_Foo", "1"), ("console_bar", "1"), ("CONSOLE_BAZ", "1"), ("Path", "C:\\")],
        );
        let env = session_env(&login, TerminalSessionId::new(), "1", &[]).expect("valid");
        for gone in ["CONSOLE_FOO", "CONSOLE_BAR", "CONSOLE_BAZ"] {
            assert_eq!(env.get(gone), None, "{gone}");
        }
        assert!(env.get("PATH").is_some() && env.get("console_session_id").is_some());
    }

    #[test]
    fn overrides_are_the_users_choice_and_invalid_ones_fail_the_launch() {
        let login = block(NameCase::Sensitive, &[("EDITOR", "vi")]);
        let overrides =
            [("EDITOR".to_owned(), "hx".to_owned()), ("TERM".to_owned(), "dumb".into())];
        let env = session_env(&login, TerminalSessionId::new(), "1", &overrides).expect("valid");
        assert_eq!(env.get("EDITOR"), Some(OsStr::new("hx")));
        assert_eq!(env.get("TERM"), Some(OsStr::new("dumb")));
        let invalid = [("A=B".to_owned(), "secret".to_owned())];
        assert_eq!(
            session_env(&login, TerminalSessionId::new(), "1", &invalid),
            Err(FailureReason::InvalidEnvironment)
        );
    }

    #[test]
    fn plan_files_are_written_below_the_integration_directory_only() {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("integration").join("1");
        let inside = dir.join("zsh").join(".zshenv");
        write_plan_files(&dir, &[(inside.clone(), b"one\n".to_vec())]).expect("written");
        assert_eq!(std::fs::read(&inside).expect("exists"), b"one\n");

        // The same bytes: the file is left alone (its modification time does not change).
        let before = std::fs::metadata(&inside).and_then(|meta| meta.modified()).expect("stat");
        write_plan_files(&dir, &[(inside.clone(), b"one\n".to_vec())]).expect("unchanged");
        let after = std::fs::metadata(&inside).and_then(|meta| meta.modified()).expect("stat");
        assert_eq!(before, after);

        // Other bytes: replaced.
        write_plan_files(&dir, &[(inside.clone(), b"two\n".to_vec())]).expect("replaced");
        assert_eq!(std::fs::read(&inside).expect("exists"), b"two\n");

        // Outside, by any spelling: nothing is written, not even the files that are inside.
        let outside = root.path().join("elsewhere.txt");
        let good = dir.join("good.txt");
        for bad in [
            outside.clone(),
            dir.join("..").join("elsewhere.txt"),
            dir.join("sub").join("..").join("..").join("..").join("elsewhere.txt"),
            dir.clone(),
            PathBuf::from("relative.txt"),
        ] {
            let files = [(good.clone(), b"x".to_vec()), (bad.clone(), b"x".to_vec())];
            assert!(write_plan_files(&dir, &files).is_err(), "{}", bad.display());
            assert!(!good.exists() && !outside.exists(), "{}", bad.display());
        }
        assert!(write_plan_files(Path::new("relative"), &[]).is_err());
    }

    #[test]
    fn spawn_errors_map_to_typed_reasons() {
        use std::io;
        let denied = PtyError::Os { op: "x", source: io::ErrorKind::PermissionDenied.into() };
        for (error, reason) in [
            (denied, FailureReason::RefusedBySecuritySoftware),
            (PtyError::ProgramNotFound("x".into()), FailureReason::ProgramNotFound),
            (PtyError::ProgramNotAbsolute("x".into()), FailureReason::ProgramNotAbsolute),
            (PtyError::CwdNotFound("x".into()), FailureReason::CwdNotFound),
            (PtyError::BatchScript("x.cmd".into()), FailureReason::BatchScript),
            (PtyError::InvalidArgument("nul"), FailureReason::InvalidArgument),
            (PtyError::BackendUnavailable("x".into()), FailureReason::PtyUnavailable),
            (PtyError::Closed, FailureReason::SpawnFailed),
        ] {
            assert_eq!(failure_reason(&error), reason, "{error}");
        }
    }
}
