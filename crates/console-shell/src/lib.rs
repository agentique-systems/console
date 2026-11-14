//! Shell integration (spec §5.4, ADR-008 with Amendments A and B, §12: `console-shell`).
//!
//! Integration scripts per shell, the launch plan that injects them without touching user
//! files, and the authenticated OSC 7711 channel. Scripts are per shell, not per OS
//! (spec §11.1 rule 5); this crate has no `cfg(target_os)` logic and does no I/O.
//!
//! # How a session gets integrated
//!
//! 1. The caller generates a [`BootstrapToken`] for the session and asks [`plan_injection`]
//!    for an [`InjectionPlan`].
//! 2. It writes [`InjectionPlan::files`] (all of them below the `integration_dir` it chose),
//!    then spawns [`InjectionPlan::program`] with [`InjectionPlan::args`] and with
//!    [`InjectionPlan::env`] applied on top of a session environment that holds no reserved
//!    variable ([`is_reserved_env`]). It keeps a [`SessionAuth`] made from the same token.
//! 3. The script running in the shell takes the token out of the environment, makes the
//!    **session nonce** inside the shell from a cryptographic random source, and announces
//!    it once, in a hello that the token authenticates. Every later marker carries the
//!    nonce: `ESC ] 7711 ; <nonce> ; <verb> [; args] ST`.
//! 4. The caller hands the payload of every OSC 7711 to [`SessionAuth::accept`], which
//!    accepts one hello, then markers under the announced nonce, and fails closed on a
//!    second hello.
//!
//! Remote hosts get the same scripts without the code that reads the token
//! ([`remote_install_snippet`]); they report on the open channel (OSC 133 with `aid`,
//! OSC 7), which is always `Unverified`.
//!
//! # Verified channel (ADR-008, with the additions this crate needed)
//!
//! | Verb | Arguments | Meaning |
//! |---|---|---|
//! | `H` under the token | shell name, shell PID, integration version, level (`full` or `partial`), `n=<nonce>` | Hello: announces the session nonce, once per session |
//! | `H` under the nonce | shell name, shell PID, integration version, level | The hello restated, to correct the level |
//! | `P` | — | Prompt start |
//! | `I` | — | Input start |
//! | `X` | base64url(command line), optional flag `t` (truncated); or no argument | Output start |
//! | `E` | exit code, or empty | Command end |
//! | `W` | base64url(cwd in the shell's own path syntax) | Working directory |
//!
//! Order at every prompt: `E` (if a command ran), `W`, `P`, the prompt text, `I`. The hello
//! comes first of all, as early as the shell allows: in bash and zsh before any user startup
//! file is read, in PowerShell and fish in the first statements of the injected text.
//!
//! # Who can see which secret
//!
//! Both secrets authenticate presentation metadata of one session and nothing else
//! (spec §5.4 rule 1). Details and the evidence are in
//! `docs/progress/spikes/M1-15-rekey.md`.
//!
//! * **The bootstrap token** is in the environment the shell starts with. Whatever runs
//!   before the injected script can read it, and so can what that starts: all PowerShell
//!   profiles (PowerShell runs them before the `-Command` text), a system-wide bashrc or
//!   `/etc/zshenv`, fish snippets that are read earlier, launcher programs that stay alive
//!   as the shell's parent, and on Linux and macOS every process of the same user
//!   (`/proc/<pid>/environ`). That is accepted, because the token is worth one hello: after
//!   the script's hello a holder can only send a second one, which makes the session
//!   unverified for the rest of its life, visibly. If a holder is first, the script's hello
//!   is the second one, with the same result.
//! * **The session nonce** never exists outside the shell process and the terminal stream.
//!   It is in no environment, on no command line and in no file. **Programs the user runs
//!   never see it.** Code that runs inside the shell can: `set` and `declare -p` list the
//!   variable in bash and fish; in PowerShell the nonce is in no variable, but calling
//!   `& $__ConsoleShell.Text` returns a marker that contains it; zsh hides the value from
//!   listings only. This is accepted: such code runs as the user, inside the session.
//! * **What stays exposed.** A holder of the token that says hello first is the verified
//!   sender until the genuine hello arrives; and if the genuine script never says hello (it
//!   cannot run, or the shell's start-up never reaches it), a holder can send the only one.
//!   The process id in a hello is a claim, not a proof. [`SessionAuth`] documents what the
//!   controller can do about it and what it cannot.

mod auth;
mod detect;
mod inject;
mod marker;
mod scripts;
mod token;

pub use auth::{AuthOutcome, AuthState, SessionAuth};
pub use detect::{ShellKind, detect_shell};
pub use inject::{
    InjectionPlan, InjectionRequest, IntegrationLevel, REKEY_SOURCE_ENV, TOKEN_ENV,
    is_reserved_env, plan_injection,
};
pub use marker::{MAX_PAYLOAD_LEN, MarkerError, VERIFIED_OSC, VerifiedMarker};
pub use scripts::{CMD_PROMPT, remote_install_snippet};
pub use token::{BootstrapToken, ShellError};

/// Version of the integration scripts, reported by the `H` verb (ADR-008). It names the
/// directory level the caller should use for `integration_dir`, so that an upgrade never
/// rewrites a script a running shell may still read (spec §6.7).
///
/// Version 2 is the first with the rekey at hello (ADR-008 Amendment B). A script of
/// version 1 that is still on disk says hello without a nonce of its own;
/// [`SessionAuth`] poisons such a session instead of trusting it.
pub const INTEGRATION_VERSION: &str = "2";
