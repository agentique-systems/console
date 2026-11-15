//! Starting a session's program: environment, shell integration, spawn, and the single plain
//! fallback (spec §5.4 "Injection", §6.6, ADR-008 with Amendment B).
//!
//! # What this module never does
//!
//! It never builds or alters a shell command line. An integrated launch uses the program,
//! arguments, and variables of `console_shell::plan_injection` unchanged; the fallback uses
//! the program and arguments of the launch specification unchanged. There is no third form.
//!
//! A session that was created without shell integration (`StartOptions::shell_integration`
//! off) takes the second form at once: nothing is planned, and nothing is written.
//!
//! # The fallback (ADR-008 Amendment B)
//!
//! When the operating system answers the integrated launch with "access denied", the program
//! is started exactly once more, plainly. Nothing else is tried, and the session says which
//! way it was started. Access denied has more than one cause (a file's permissions, security
//! software that refuses the launch line); the session names what happened, not who did it.
//!
//! # The environment of a session (spec §6.6)
//!
//! The rule is `console_shell`'s ("What the caller must do", item 1): **a session inherits no
//! `CONSOLE_…` variable** (`console_shell::is_reserved_env`: the prefix, compared without
//! regard to ASCII case on every platform), from nowhere.
//!
//! 1. The user's login environment as of now ([`LoginEnvSource`]; on Windows rebuilt from
//!    the registry, never the daemon's own block), **without every reserved variable**:
//!    the daemon's own settings, another session's identity or CROP endpoint, a start-up
//!    token of the session the daemon itself was started from.
//! 2. `TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, and this session's
//!    `CONSOLE_SESSION_ID` (`console_platform::procenv::session_environment`). The CROP
//!    endpoint variables of spec §8.2 will be set here too, by the daemon, once CROP exists.
//! 3. The launch specification's overrides, in order, **without the reserved ones**: an
//!    override cannot name a `CONSOLE_…` variable (it is left out, with a warning that
//!    names it).
//! 4. For an integrated launch only, the injection plan's variables, which win over
//!    everything: the start-up token and the shell-specific hooks. They exist in the child's
//!    initial environment and nowhere else: not in a log, not in [`SessionInfo`], and not in
//!    the environment of the plain fallback. The plan and the environment block built from
//!    it are dropped as soon as the child is spawned, and the token is handed to the
//!    session's verifier, which keeps a fingerprint of it.
//!
//! [`SessionInfo`]: super::SessionInfo

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use console_domain::{EnvPath, ExecEnv, TerminalSessionId};
use console_platform::fs::{create_private_dir_all, write_atomic};
use console_platform::procenv::{
    EnvBlock, EnvError, LoginEnv, SessionIdentity, session_environment,
};
use console_pty::{PtyError, PtySize, SpawnSpec};
use console_shell::{
    BootstrapToken, InjectionRequest, IntegrationLevel, TOKEN_ENV, detect_shell, is_reserved_env,
    plan_injection,
};

use super::pty::{PtyHost, SpawnedPty, is_access_denied};
use super::types::{FailureReason, LaunchPath, PlainReason, SessionConfig};
use super::verify::{IntegratedLaunch, SessionVerifier, VerifierFactory};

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
    /// `false`: start the program plainly, without planning an integration
    /// ([`StartOptions::shell_integration`](super::StartOptions::shell_integration)).
    pub shell_integration: bool,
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

/// Whether `name` is a variable no session inherits (`console_shell::is_reserved_env`). A
/// name that is not Unicode is judged by its lossy form, which keeps an ASCII prefix as it is.
fn is_reserved(name: &OsStr) -> bool {
    is_reserved_env(&name.to_string_lossy())
}

/// The environment of a session before the injection plan's variables (steps 1 to 3 of the
/// module documentation).
pub(crate) fn session_env(
    login: &EnvBlock,
    session: TerminalSessionId,
    console_version: &str,
    overrides: &[(String, String)],
) -> Result<EnvBlock, FailureReason> {
    let mut inherited = EnvBlock::new(login.case());
    for (name, value) in login.iter() {
        if !is_reserved(name) {
            inherited.set(name, value);
        }
    }
    let overrides: Vec<(String, String)> = overrides
        .iter()
        .filter(|(name, _)| {
            let reserved = is_reserved_env(name);
            if reserved {
                // The name is one of Console's own, so it says nothing about the user.
                tracing::warn!(
                    session = %session,
                    name = %name.chars().take(64).collect::<String>(),
                    "a launch spec override names a reserved variable; left out"
                );
            }
            !reserved
        })
        .cloned()
        .collect();
    let session_id = session.to_string();
    let identity = SessionIdentity { session_id: &session_id, console_version };
    session_environment(inherited, &identity, &overrides).map_err(|error| {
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
    match error {
        PtyError::AccessDenied(_) => FailureReason::AccessDenied,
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

    if !deps.shell_integration {
        // Asked for by whoever created the session: no token, no file, no other launch line.
        return spawn_plain(PlainReason::Disabled);
    }

    // The plan: what to start instead, and what to put into the environment and on disk.
    let Ok(token) = BootstrapToken::generate() else {
        tracing::warn!(session = %config.id, "no random source; starting without integration");
        return spawn_plain(PlainReason::NotPrepared);
    };
    let visible_env: Vec<(String, String)> = base
        .iter()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value.to_str()?.to_owned())))
        .collect();
    let shell = detect_shell(&spec.program);
    let plan = plan_injection(&InjectionRequest {
        shell,
        program: &spec.program,
        args: &spec.args,
        env: &visible_env,
        token: &token,
        integration_dir: &config.integration_dir,
    });
    let level = plan.level;
    if level == IntegrationLevel::None {
        return spawn_plain(PlainReason::NotAvailable);
    }
    // A plan carries the token exactly when a script will be there to take it (`cmd.exe`
    // has none): only then is there a verified channel, and a verifier for it.
    let has_verified_channel = plan.env.iter().any(|(name, _)| name == TOKEN_ENV);
    if write_plan_files(&config.integration_dir, &plan.files).is_err() {
        tracing::warn!(session = %config.id, "integration not prepared; starting without it");
        return spawn_plain(PlainReason::NotPrepared);
    }

    // From here to the spawn the plan's variables are a secret (they hold the start-up token
    // as plain text): never logged, and dropped right after, whatever the spawn's outcome.
    let spawned = {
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
        drop(plan);
        deps.pty.spawn(&integrated)
    };
    match spawned {
        Ok(pty) => {
            let verifier = has_verified_channel.then(|| {
                deps.verifier.verifier(IntegratedLaunch {
                    session: config.id,
                    token,
                    pid: pty.control.pid(),
                    shell,
                    program: spec.program.clone(),
                    level,
                })
            });
            Ok(Launched { pty, path: LaunchPath::Integrated(level), verifier })
        }
        Err(error) if is_access_denied(&error) => {
            // ADR-008 Amendment B: stop at the first refusal, try no variant of the
            // integrated launch, and start the program once as the user asked for it.
            tracing::warn!(
                session = %config.id,
                "the integrated launch was refused (access denied); starting once without \
                 shell integration"
            );
            spawn_plain(PlainReason::AccessDenied)
        }
        Err(error) => Err(LaunchFailure {
            reason: failure_reason(&error),
            path: Some(LaunchPath::Integrated(level)),
        }),
    }
}

#[cfg(test)]
mod tests {
    use console_platform::procenv::NameCase;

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
                // Reserved on every platform, also where names differ by case.
                ("console_lower", "x"),
                ("Console_Mixed", "x"),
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
        assert_eq!(console, ["CONSOLEX", "CONSOLE_SESSION_ID"]);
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

        // An override cannot name a reserved variable: it is left out, the rest applies.
        let id = TerminalSessionId::new();
        let reserved = [
            ("CONSOLE_BOOTSTRAP_TOKEN".to_owned(), "00000000000000000000000000000000".to_owned()),
            ("console_session_id".to_owned(), "another session".to_owned()),
            ("CONSOLE_REKEY_SOURCE".to_owned(), "none".to_owned()),
            ("EDITOR".to_owned(), "hx".to_owned()),
        ];
        let env = session_env(&login, id, "1", &reserved).expect("valid");
        assert_eq!(env.get("CONSOLE_BOOTSTRAP_TOKEN"), None);
        assert_eq!(env.get("CONSOLE_REKEY_SOURCE"), None);
        assert_eq!(env.get("console_session_id"), None, "no second spelling of the id");
        assert_eq!(env.get("CONSOLE_SESSION_ID"), Some(OsStr::new(&id.to_string())));
        assert_eq!(env.get("EDITOR"), Some(OsStr::new("hx")));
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

    /// A host that starts nothing and remembers what it was asked to start.
    #[derive(Default)]
    struct RecordingHost(std::sync::Mutex<Vec<SpawnSpec>>);

    impl PtyHost for RecordingHost {
        fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
            self.0.lock().unwrap().push(spec.clone());
            Err(PtyError::ProgramNotFound(PathBuf::from(&spec.program)))
        }
    }

    struct NoVerifier;

    impl VerifierFactory for NoVerifier {
        fn verifier(&self, _: IntegratedLaunch) -> Box<dyn SessionVerifier> {
            panic!("no integrated launch can succeed with this host");
        }
    }

    struct Login(EnvBlock);

    impl LoginEnvSource for Login {
        fn current(&self) -> Result<EnvBlock, EnvError> {
            Ok(self.0.clone())
        }
    }

    /// A session created without shell integration is started exactly as its launch
    /// specification says: one spawn, the program and arguments unchanged, no start-up
    /// token, and no integration file (spec §5.4 "Injection": off per session).
    #[test]
    fn a_session_without_shell_integration_is_started_plainly_and_nothing_is_written() {
        let root = tempfile::tempdir().expect("temp dir");
        let integration_dir = root.path().join("integration");
        // A program that has an integration: with it, the plan would start something else.
        let program = root.path().join("bin").join("bash").to_string_lossy().into_owned();
        let config = SessionConfig {
            id: TerminalSessionId::new(),
            document: console_domain::DocumentId::new(),
            launch: console_domain::LaunchSpec {
                env: ExecEnv::Host,
                program: program.clone(),
                args: vec!["-l".to_owned()],
                cwd: Some(EnvPath::Host(root.path().to_path_buf())),
                env_overrides: Vec::new(),
            },
            size: (80, 24),
            integration_dir: integration_dir.clone(),
            limits: crate::session::SessionLimits::default(),
            engine: console_blocks::EngineConfig::default(),
        };
        let login = Login(block(NameCase::NATIVE, &[("PATH", "/bin")]));

        let attempt = |shell_integration: bool| {
            let host = RecordingHost::default();
            let deps = LaunchDeps {
                pty: &host,
                login_env: &login,
                verifier: &NoVerifier,
                console_version: "9.9",
                shell_integration,
            };
            let failure = launch(&config, (80, 24), &deps).err().expect("the host starts nothing");
            (failure, host.0.into_inner().unwrap())
        };

        let (failure, specs) = attempt(false);
        assert_eq!(failure.path, Some(LaunchPath::Plain(PlainReason::Disabled)));
        assert_eq!(failure.reason, FailureReason::ProgramNotFound);
        assert_eq!(specs.len(), 1, "exactly one spawn");
        assert_eq!(specs[0].program, OsString::from(&program));
        assert_eq!(specs[0].args, [OsString::from("-l")]);
        assert!(specs[0].env.iter().all(|(name, _)| name != TOKEN_ENV), "no start-up token");
        assert!(!integration_dir.exists(), "no integration file was written");

        // The same request with integration plans one: that is what the option turns off.
        let (failure, specs) = attempt(true);
        assert_eq!(failure.path, Some(LaunchPath::Integrated(IntegrationLevel::Full)));
        assert_eq!(specs.len(), 1);
        assert!(specs[0].env.iter().any(|(name, _)| name == TOKEN_ENV));
    }

    #[test]
    fn spawn_errors_map_to_typed_reasons() {
        use std::io;
        let denied = PtyError::AccessDenied("x".into());
        let not_a_launch = PtyError::Os { op: "x", source: io::ErrorKind::PermissionDenied.into() };
        for (error, reason) in [
            (denied, FailureReason::AccessDenied),
            (not_a_launch, FailureReason::SpawnFailed),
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
