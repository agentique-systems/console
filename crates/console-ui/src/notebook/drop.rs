//! Files dropped on a notebook surface (spec §13.4, §18 Scenario Q): the input editor (or the
//! live cell, while it has the keyboard) receives each path in the syntax of the surface's
//! kernel, quoted for its shell, one word each, separated by a space.
//!
//! * A kernel on the host gets the path as the host names it: `'C:\src\app\file.txt'` for
//!   PowerShell.
//! * A WSL2 kernel gets the path as its distribution names it, translated **inside the
//!   distribution** (`translate_path`: the kernel's agent with `wslpath` rules, spec §13.4,
//!   never by rewriting the string here): `'/mnt/c/src/app/file.txt'` for bash. The pane asks
//!   for every path of the drop and inserts the words once every answer is in
//!   ([`PendingDrop`]).
//! * Quoting follows the kernel's shell ([`quoting_of`], `console_domain::quote`): PowerShell,
//!   cmd, fish, or POSIX (sh, bash, zsh, dash, ksh, mksh, ash, yash, busybox). Any other shell
//!   (tcsh, csh, nu, xonsh, …), or one not known yet (a WSL2 kernel before its agent said which,
//!   or in fallback mode), gets nothing: its quoting rules differ, and a guess could run part
//!   of the name. A path that cannot be quoted for the shell (a control character, `%` or `"`
//!   for cmd) inserts nothing either, and neither does a path the distribution has no form for;
//!   the pane says why.
//!
//! At most [`MAX_DROPPED_PATHS`] paths of one drop are taken.

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::kernel::KernelSessionInfo;
use console_domain::quote::{QuoteError, ShellQuoting, quote_for_shell};

/// Most paths of one drop that are inserted *(tunable)*; the rest are left out, and the pane
/// says so.
pub const MAX_DROPPED_PATHS: usize = 32;

/// How the shell of `kernel` reads a quoted word: by its program's name, and for a WSL2 kernel
/// that names none, by the shell its agent reported (spec §6.10). `None` for a shell whose
/// rules are not known here (module documentation).
#[must_use]
pub fn quoting_of(kernel: &KernelSessionInfo) -> Option<ShellQuoting> {
    let reported = kernel.wsl.as_ref().and_then(|wsl| wsl.identity.as_ref());
    let program = match reported {
        Some(identity) if kernel.launch.program.is_empty() => identity.shell.as_str(),
        _ => kernel.launch.program.as_str(),
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program).to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "pwsh" | "powershell" => Some(ShellQuoting::PowerShell),
        "cmd" => Some(ShellQuoting::Cmd),
        "fish" => Some(ShellQuoting::Fish),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "yash" | "busybox" => {
            Some(ShellQuoting::Posix)
        }
        _ => None,
    }
}

/// The text a drop inserts: each path quoted for `quoting`, separated by one space.
pub fn quoted_words<S: AsRef<str>>(
    paths: &[S],
    quoting: ShellQuoting,
) -> Result<String, QuoteError> {
    let words: Vec<String> = paths
        .iter()
        .map(|path| quote_for_shell(path.as_ref(), quoting))
        .collect::<Result<_, _>>()?;
    Ok(words.join(" "))
}

/// What a drop on a surface whose kernel runs in `env` does with `paths` (the host's own
/// paths, as the platform gave them): insert them as they are, or translate them inside a
/// WSL2 distribution first. `None` when no path is text (a path the host cannot write as
/// UTF-8 has no form a shell is given).
#[must_use]
pub fn plan(paths: &[std::path::PathBuf], env: &ExecEnv) -> Option<DropPlan> {
    let texts: Vec<String> = paths
        .iter()
        .take(MAX_DROPPED_PATHS)
        .filter_map(|path| path.to_str().map(str::to_owned))
        .collect();
    if texts.is_empty() {
        return None;
    }
    Some(match env {
        ExecEnv::Host => DropPlan::Insert(texts),
        ExecEnv::Wsl { .. } => DropPlan::Translate(
            texts.into_iter().map(|text| EnvPath::Host(std::path::PathBuf::from(text))).collect(),
        ),
    })
}

/// What a drop does ([`plan`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropPlan {
    /// Insert these paths, quoted.
    Insert(Vec<String>),
    /// Ask for each of these host paths in the kernel's distribution first ([`PendingDrop`]).
    Translate(Vec<EnvPath>),
}

/// A drop on a WSL2 surface whose paths are being translated: the answers by request id, kept
/// in the order of the drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDrop {
    ids: Vec<u64>,
    found: Vec<Option<String>>,
    quoting: ShellQuoting,
    failed: Option<String>,
}

impl PendingDrop {
    /// A drop waiting for the answers to the requests `ids`, one per path in order.
    #[must_use]
    pub fn new(ids: Vec<u64>, quoting: ShellQuoting) -> Self {
        let found = vec![None; ids.len()];
        Self { ids, found, quoting, failed: None }
    }

    /// Whether `id` is one of its requests.
    #[must_use]
    pub fn wants(&self, id: u64) -> bool {
        self.ids.contains(&id)
    }

    /// Takes the answer to request `id`; once every path is answered, the text to insert, or
    /// why nothing is inserted (the first refusal).
    pub fn answered(
        &mut self,
        id: u64,
        result: Result<EnvPath, String>,
    ) -> Option<Result<String, String>> {
        let at = self.ids.iter().position(|known| *known == id)?;
        match result {
            Ok(EnvPath::Wsl { path, .. }) => self.found[at] = Some(path),
            Ok(EnvPath::Host(_)) => {
                self.found[at] = Some(String::new());
                self.failed.get_or_insert_with(|| "the path was not translated".to_owned());
            }
            Err(why) => {
                self.found[at] = Some(String::new());
                self.failed.get_or_insert(why);
            }
        }
        if self.found.iter().any(Option::is_none) {
            return None;
        }
        if let Some(why) = self.failed.take() {
            return Some(Err(why));
        }
        let paths: Vec<String> = self.found.iter().flatten().cloned().collect();
        Some(quoted_words(&paths, self.quoting).map_err(|error| error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use console_domain::ids::{KernelSessionId, SurfaceId};
    use console_domain::kernel::{
        KernelLevel, KernelState, LaunchSpec, TerminalSize, WslIdentity, WslKernel,
    };
    use proptest::prelude::*;

    use super::*;

    fn kernel(env: ExecEnv, program: &str, wsl: Option<WslKernel>) -> KernelSessionInfo {
        KernelSessionInfo {
            id: KernelSessionId::new(),
            surface: SurfaceId::new(),
            launch: LaunchSpec {
                env,
                program: program.into(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
            level: KernelLevel::Full,
            state: KernelState::Idle,
            size: TerminalSize::new(80, 24).unwrap(),
            cwd: None,
            fallback_run: None,
            wsl,
        }
    }

    fn ubuntu() -> ExecEnv {
        ExecEnv::Wsl { distro: "Ubuntu".into() }
    }

    #[test]
    fn the_shell_decides_the_quoting() {
        let host = |program| quoting_of(&kernel(ExecEnv::Host, program, None));
        let pwsh = host(r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(pwsh, Some(ShellQuoting::PowerShell));
        assert_eq!(
            host(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            Some(ShellQuoting::PowerShell)
        );
        assert_eq!(host(r"C:\Windows\System32\cmd.exe"), Some(ShellQuoting::Cmd));
        assert_eq!(host(r"C:\Program Files\Git\bin\bash.exe"), Some(ShellQuoting::Posix));
        assert_eq!(host("/usr/bin/fish"), Some(ShellQuoting::Fish));
        assert_eq!(host("/bin/zsh"), Some(ShellQuoting::Posix));
        // Security review (M3-14): shells with other rules get no guess.
        for other in ["/bin/tcsh", "/bin/csh", "/usr/bin/nu", "/usr/bin/xonsh", "elvish.exe"] {
            assert_eq!(host(other), None, "{other}");
        }
        // A WSL2 kernel that names no program: the shell its agent reported.
        let reported = |shell: &str| {
            let identity = WslIdentity { user: "dev".into(), shell: shell.into() };
            let wsl = WslKernel { identity: Some(identity), fallback: None };
            quoting_of(&kernel(ubuntu(), "", Some(wsl)))
        };
        assert_eq!(reported("/usr/bin/fish"), Some(ShellQuoting::Fish));
        assert_eq!(reported("/bin/bash"), Some(ShellQuoting::Posix));
        assert_eq!(reported("/usr/bin/tcsh"), None);
        // Before the agent said which shell, or in fallback mode: not known.
        assert_eq!(quoting_of(&kernel(ubuntu(), "", None)), None);
    }

    /// Spec §18 Scenario Q, both forms.
    #[test]
    fn scenario_q_gives_both_path_forms() {
        let file = PathBuf::from(r"C:\src\app\file.txt");
        let Some(DropPlan::Insert(paths)) = plan(std::slice::from_ref(&file), &ExecEnv::Host)
        else {
            panic!("a host kernel takes the path as it is")
        };
        assert_eq!(
            quoted_words(&paths, ShellQuoting::PowerShell).unwrap(),
            r"'C:\src\app\file.txt'"
        );

        let Some(DropPlan::Translate(asked)) = plan(&[file], &ubuntu()) else {
            panic!("a WSL2 kernel's path is translated inside the distribution")
        };
        assert_eq!(asked, [EnvPath::Host(r"C:\src\app\file.txt".into())]);
        let mut pending = PendingDrop::new(vec![7], ShellQuoting::Posix);
        let translated =
            EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src/app/file.txt".into() };
        assert_eq!(
            pending.answered(7, Ok(translated)),
            Some(Ok("'/mnt/c/src/app/file.txt'".into()))
        );
    }

    #[test]
    fn a_drop_of_several_waits_for_every_answer_and_keeps_their_order() {
        let mut pending = PendingDrop::new(vec![1, 2], ShellQuoting::Posix);
        assert!(pending.wants(2) && !pending.wants(3));
        assert_eq!(pending.answered(3, Err("x".into())), None, "not one of its requests");
        let path = |path: &str| Ok(EnvPath::Wsl { distro: "Ubuntu".into(), path: path.into() });
        assert_eq!(pending.answered(2, path("/b c")), None);
        assert_eq!(pending.answered(1, path("/a")), Some(Ok("'/a' '/b c'".into())));
        // One refusal inserts nothing and says why.
        let mut pending = PendingDrop::new(vec![1, 2], ShellQuoting::Posix);
        assert_eq!(pending.answered(1, Err("no live kernel session".into())), None);
        assert_eq!(pending.answered(2, path("/b")), Some(Err("no live kernel session".into())));
    }

    #[test]
    fn what_cannot_be_quoted_is_refused_and_bounds_hold() {
        assert!(quoted_words(&["C:\\100%\\x"], ShellQuoting::Cmd).is_err());
        assert!(quoted_words(&["/a\u{1b}b"], ShellQuoting::Posix).is_err());
        let many: Vec<PathBuf> = (0..100).map(|n| PathBuf::from(format!("C:\\f{n}"))).collect();
        let Some(DropPlan::Insert(taken)) = plan(&many, &ExecEnv::Host) else { panic!() };
        assert_eq!(taken.len(), MAX_DROPPED_PATHS);
        assert_eq!(plan(&[], &ExecEnv::Host), None);
    }

    /// Spec §13.4: whatever a path holds (spaces, quotes, `$`, backticks, Unicode, a long
    /// path), the shell reads back exactly that path: the quoted word is the path with the
    /// shell's own quote escapes, nothing else.
    fn unquote(word: &str, quoting: ShellQuoting) -> String {
        let inner = &word[1..word.len() - 1];
        match quoting {
            ShellQuoting::Posix => inner.replace(r"'\''", "'"),
            ShellQuoting::PowerShell => {
                let mut out = String::new();
                let mut chars = inner.chars().peekable();
                while let Some(ch) = chars.next() {
                    out.push(ch);
                    if matches!(ch, '\'' | '\u{2018}'..='\u{201B}') {
                        chars.next();
                    }
                }
                out
            }
            ShellQuoting::Fish => {
                // Every backslash fish's quoting wrote starts an escape of the next character.
                let mut out = String::new();
                let mut chars = inner.chars();
                while let Some(ch) = chars.next() {
                    out.extend(if ch == '\\' { chars.next() } else { Some(ch) });
                }
                out
            }
            ShellQuoting::Cmd => inner.to_owned(),
        }
    }

    proptest! {
        #[test]
        fn quoting_round_trips_for_every_shell(
            path in "[ a-zA-Z0-9'\"$`\\\\/:._()&;|<>!*?~#é漢\u{2018}\u{2019}-]{0,40}",
            long in 0usize..300,
        ) {
            let path = format!("{path}{}", "x".repeat(long));
            for quoting in [ShellQuoting::Posix, ShellQuoting::PowerShell, ShellQuoting::Fish] {
                let word = quoted_words(&[path.as_str()], quoting).unwrap();
                prop_assert!(word.starts_with('\'') && word.ends_with('\''), "{word}");
                prop_assert_eq!(unquote(&word, quoting), path.clone());
            }
            match quoted_words(&[path.as_str()], ShellQuoting::Cmd) {
                Ok(word) => prop_assert!(!path.contains(['%', '"']) && word.starts_with('"')),
                Err(_) => prop_assert!(path.contains(['%', '"'])),
            }
        }
    }
}
