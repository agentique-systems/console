//! Shell integration (spec §5.4, ADR-008, §12: `console-shell`).
//!
//! Integration scripts per shell, the launch plan that injects them without touching user
//! files, and the nonce-authenticated OSC 7711 channel. Scripts are per shell, not per OS
//! (spec §11.1 rule 5); this crate has no `cfg(target_os)` logic and does no I/O.
//!
//! # How a session gets integrated
//!
//! 1. The caller generates a [`Nonce`] for the session and asks [`plan_injection`] for an
//!    [`InjectionPlan`].
//! 2. It writes [`InjectionPlan::files`] (all of them below the `integration_dir` it chose),
//!    then spawns [`InjectionPlan::program`] with [`InjectionPlan::args`] and with
//!    [`InjectionPlan::env`] applied on top of the session environment.
//! 3. The script running in the shell reports on the **verified channel**:
//!    `ESC ] 7711 ; <nonce> ; <verb> [; args] ST`. The caller hands the payload of every
//!    OSC 7711 to [`parse_verified`], which checks the nonce in constant time.
//!
//! Remote hosts get the same scripts without a nonce ([`remote_install_snippet`]); they then
//! report on the open channel (OSC 133 with `aid`, OSC 7), which is always `Unverified`.
//!
//! # Verified channel (ADR-008, with the additions this crate needed)
//!
//! | Verb | Arguments | Meaning |
//! |---|---|---|
//! | `H` | shell name, shell PID, integration version, level (`full` or `partial`) | Hello, once per shell start |
//! | `P` | — | Prompt start |
//! | `I` | — | Input start |
//! | `X` | base64url(command line), optional flag `t` (truncated); or no argument | Output start |
//! | `E` | exit code, or empty | Command end |
//! | `W` | base64url(cwd in the shell's own path syntax) | Working directory |
//!
//! Order at every prompt: `E` (if a command ran), `W`, `P`, the prompt text, `I`.
//!
//! # Who can see the nonce
//!
//! The nonce authenticates presentation metadata of one session and nothing else (spec §5.4
//! rule 1). It reaches the shell in `CONSOLE_NONCE`; the script moves it into the shell and
//! removes the variable. What that does and does not achieve, per shell (details and the
//! evidence are in `docs/progress/spikes/M1-06-shells.md`):
//!
//! * **Programs the user runs from the prompt never see it**, in every shell: the variable is
//!   gone before the first prompt (tested for pwsh, Windows PowerShell and Git Bash; cmd
//!   never gets a nonce).
//! * **Start-up files that run before the script do see it, and so does what they start.**
//!   PowerShell: all profiles, because PowerShell runs them before the `-Command` text (a
//!   known gap, open). bash: the system bashrc that bash reads before `--init-file`
//!   (`/etc/bash.bashrc`), but not the user's files, which the wrapper sources after it has
//!   taken the nonce. zsh: `/etc/zshenv`, which runs before the wrapper's `.zshenv`. fish
//!   (unverified): probably the user's own `conf.d` snippets, which fish is expected to read
//!   before vendor snippets such as Console's.
//! * **Code that runs inside the shell can read it**: `set` and `declare -p` list the variable
//!   in bash and fish; in PowerShell the nonce is in no variable, but calling
//!   `& $__ConsoleShell.Text` returns a marker that contains it; zsh hides the value from
//!   listings only. This is accepted: such code runs as the user, inside the session.
//! * **On Linux and macOS the initial environment of a process stays readable** by processes
//!   of the same user (`/proc/<pid>/environ`, `ps e`) after the shell has removed the
//!   variable. An environment variable is therefore a weak transport there; the spike report
//!   proposes an ADR-008 amendment (an inherited descriptor or a one-shot file). On Windows
//!   the same holds for launcher programs that start the real shell and stay alive (Git's
//!   `bin\bash.exe`, a pwsh installed as a .NET tool): the launcher keeps the environment it
//!   was started with.

mod detect;
mod inject;
mod marker;
mod nonce;
mod scripts;

pub use detect::{ShellKind, detect_shell};
pub use inject::{InjectionPlan, InjectionRequest, IntegrationLevel, NONCE_ENV, plan_injection};
pub use marker::{
    MAX_PAYLOAD_LEN, MarkerError, VERIFIED_OSC, VerifiedMarker, encode_verified, parse_verified,
};
pub use nonce::{Nonce, ShellError};
pub use scripts::{CMD_PROMPT, remote_install_snippet};

/// Version of the integration scripts, reported by the `H` verb (ADR-008). It names the
/// directory level the caller should use for `integration_dir`, so that an upgrade never
/// rewrites a script a running shell may still read (spec §6.7).
pub const INTEGRATION_VERSION: &str = "1";
