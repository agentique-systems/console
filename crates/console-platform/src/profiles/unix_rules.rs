//! Linux and macOS detection rules (spec §10.5): the login shell plus installed bash, zsh,
//! fish, and pwsh. The default profile is the login shell.
//!
//! Pure string and lookup logic over a [`SystemView`]; it compiles and is tested on every host.

use super::{
    Collector, DetectedProfile, Detection, HostOs, ProfileSource, ShellFamily, SystemView,
    clean_version, host_profile,
};

/// The shells spec §10.5 names, in the order they are listed after the login shell:
/// `(executable name, id, display name, family)`.
const KNOWN_SHELLS: [(&str, &str, &str, ShellFamily); 4] = [
    ("bash", "host:bash", "Bash", ShellFamily::Bash),
    ("zsh", "host:zsh", "Zsh", ShellFamily::Zsh),
    ("fish", "host:fish", "fish", ShellFamily::Fish),
    ("pwsh", "host:pwsh", "PowerShell", ShellFamily::Pwsh),
];

/// Directories searched after `PATH` and `/etc/shells`. A GUI started from a desktop launcher
/// often has a minimal `PATH`, so package-manager locations are listed explicitly.
const COMMON_DIRS: [&str; 6] = [
    "/usr/local/bin",
    "/opt/homebrew/bin",
    "/usr/bin",
    "/bin",
    "/snap/bin",
    "/home/linuxbrew/.linuxbrew/bin",
];
/// Where Microsoft's packages install PowerShell when no link is on `PATH`.
const PWSH_EXTRA: [&str; 2] =
    ["/opt/microsoft/powershell/7/pwsh", "/usr/local/microsoft/powershell/7/pwsh"];

/// passwd entries of accounts that must not log in name one of these instead of a shell.
const NOT_A_SHELL: [&str; 2] = ["nologin", "false"];

/// Bounds on what one detection looks at, so a damaged environment cannot make it slow.
const MAX_PATH_DIRS: usize = 512;
const MAX_ETC_SHELLS: usize = 256;

/// Order of the result: the login shell, then bash, zsh, fish, pwsh (each once).
pub(super) fn detect(sys: &dyn SystemView, os: HostOs) -> Detection {
    let mut out = Collector::new(os);

    let mut path_dirs: Vec<String> = Vec::new();
    for dir in sys.env("PATH").unwrap_or_default().split(':').filter_map(absolute_path) {
        if path_dirs.len() == MAX_PATH_DIRS {
            break;
        }
        if !path_dirs.contains(&dir) {
            path_dirs.push(dir);
        }
    }
    let listed_shells: Vec<String> = sys
        .etc_shells()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| absolute_path(line.split('#').next().unwrap_or_default()))
        .take(MAX_ETC_SHELLS)
        .collect();

    let login = login_shell(sys, &mut out);
    let login_id = login.as_deref().map(|path| {
        let profile = shell_profile(sys, os, path);
        let id = profile.id.clone();
        out.push(profile);
        id
    });

    for (name, id, _, _) in KNOWN_SHELLS {
        if login_id.as_deref() == Some(id) {
            continue;
        }
        // What typing the name starts, then what the system declares as a login shell, then
        // the usual installation directories.
        let found = path_dirs
            .iter()
            .map(|dir| join(dir, name))
            .chain(listed_shells.iter().filter(|path| file_name(path) == name).cloned())
            .chain(COMMON_DIRS.iter().map(|dir| join(dir, name)))
            .chain(PWSH_EXTRA.iter().filter(|_| name == "pwsh").map(|path| (*path).to_owned()))
            .find(|path| sys.file_exists(path));
        if let Some(path) = found {
            out.push(shell_profile(sys, os, &path));
        }
    }

    // Spec §10.5: the default profile is the user's login shell.
    match login_id {
        Some(id) => out.finish(&[id.as_str()]),
        None => out.finish(&[]),
    }
}

/// The user's login shell: the passwd entry, which is authoritative. `$SHELL` is only a hint
/// (it is inherited, and may be stale or set by a parent program), so it is used only when the
/// passwd entry is missing or unusable, and `/bin/sh` only after that.
fn login_shell(sys: &dyn SystemView, out: &mut Collector) -> Option<String> {
    match sys.passwd_shell() {
        Some(raw) => match usable_shell(sys, &raw) {
            Ok(path) => return Some(path),
            Err(reason) => out.warn(format!("login shell {raw:?} from passwd {reason}")),
        },
        None => out.warn("no login shell in the passwd database".to_owned()),
    }
    if let Some(path) = sys.env("SHELL").and_then(|raw| usable_shell(sys, &raw).ok()) {
        out.warn(format!("using $SHELL ({path}) as the login shell"));
        return Some(path);
    }
    if let Ok(path) = usable_shell(sys, "/bin/sh") {
        out.warn("using /bin/sh as the login shell".to_owned());
        return Some(path);
    }
    None
}

/// `raw` as a shell that can be started, or why it cannot.
fn usable_shell(sys: &dyn SystemView, raw: &str) -> Result<String, &'static str> {
    let path = absolute_path(raw).ok_or("is not an absolute path")?;
    if NOT_A_SHELL.contains(&file_name(&path)) {
        return Err("does not allow logins");
    }
    if !sys.file_exists(&path) {
        return Err("is not an executable file");
    }
    Ok(path)
}

/// An absolute path without trailing separators. `None`: empty, relative, the root itself, or
/// containing control characters.
fn absolute_path(raw: &str) -> Option<String> {
    let path = raw.trim().trim_end_matches('/');
    let usable = path.starts_with('/') && !path.chars().any(char::is_control);
    usable.then(|| path.to_owned())
}

fn join(dir: &str, name: &str) -> String {
    format!("{dir}/{name}")
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The profile for the shell at `path`: one of the known kinds by its file name, otherwise a
/// profile named after the file (`host:ksh`, `host:nu`, …).
fn shell_profile(sys: &dyn SystemView, os: HostOs, path: &str) -> DetectedProfile {
    let file = file_name(path);
    let known = KNOWN_SHELLS.iter().find(|(name, ..)| *name == file);
    // macOS terminals start login shells: a GUI app does not inherit a login environment, so
    // `~/.zprofile` and friends run in the terminal. Linux terminals start plain interactive
    // shells. Only shells known to accept `-l` get it.
    let args: &[&str] = if os == HostOs::MacOs && known.is_some() { &["-l"] } else { &[] };
    let mut profile = match known {
        Some((_, id, name, family)) => {
            host_profile(id, name, *family, ProfileSource::HostShell, path.to_owned(), args)
        }
        None => host_profile(
            &format!("host:{}", id_part(file)),
            file,
            ShellFamily::Other,
            ProfileSource::HostShell,
            path.to_owned(),
            args,
        ),
    };
    profile.version = sys.file_version(path).and_then(|version| clean_version(&version));
    profile
}

/// A file name as the variable part of a profile id: lower-case ASCII letters, digits, `.`,
/// `_`, `-`; anything else becomes `-`.
fn id_part(file: &str) -> String {
    let part: String = file
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '.' | '_' | '-') => c,
            _ => '-',
        })
        .collect();
    if part.is_empty() { "login".to_owned() } else { part }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_are_trimmed_and_relative_ones_rejected() {
        assert_eq!(absolute_path(" /bin/zsh \n"), Some("/bin/zsh".to_owned()));
        assert_eq!(absolute_path("/usr/local/bin/"), Some("/usr/local/bin".to_owned()));
        for rejected in ["", "zsh", "./zsh", "/", "//", "/bin/z\u{0}sh", "/bin/z\tsh"] {
            assert_eq!(absolute_path(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn id_parts_are_lowercase_and_restricted() {
        assert_eq!(id_part("ksh93"), "ksh93");
        assert_eq!(id_part("Nu Shell"), "nu-shell");
        assert_eq!(id_part("é"), "-");
        assert_eq!(id_part(""), "login");
    }
}
