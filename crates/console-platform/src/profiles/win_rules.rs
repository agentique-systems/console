//! Windows detection rules (spec §10.5): PowerShell 7, Windows PowerShell, cmd, Git Bash,
//! MSYS2, and the registered WSL distributions (spec §6.8 "Discovery", registry route).
//!
//! Pure string and lookup logic over a [`SystemView`]; it compiles and is tested on every host.
//!
//! Only paths on local drives are probed. Two checks apply before the filesystem is touched:
//!
//! * the path must be a drive path (`X:\…`, `\\?\X:\…`): a relative entry would depend on the
//!   working directory, and a UNC path names a server;
//! * the drive must be a fixed local volume ([`SystemView::is_local_drive`]): a mapped network
//!   drive looks like any other drive path, and a query on it can block for as long as its
//!   server does. Removable and optical drives and letters without a volume are skipped too.
//!
//! Every filesystem query of these rules goes through [`Ctx`], which applies the second check.

use std::cell::RefCell;

use console_domain::{ExecEnv, LaunchSpec};

use super::wsl_list::{self, WslListing};
use super::{
    Collector, DetectedProfile, Detection, HostOs, ProfileSource, RegHive, RegValue, ShellFamily,
    SystemView, clean_version, host_profile,
};

/// Per-user registrations of WSL distributions, one `{GUID}` subkey each.
const LXSS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
/// Where the Git for Windows installer records `InstallPath`: machine-wide (64-bit and 32-bit
/// views) and per-user installs.
const GIT_KEYS: [(RegHive, &str); 3] = [
    (RegHive::LocalMachine, r"SOFTWARE\GitForWindows"),
    (RegHive::LocalMachine, r"SOFTWARE\WOW6432Node\GitForWindows"),
    (RegHive::CurrentUser, r"SOFTWARE\GitForWindows"),
];
/// Holds the version Windows PowerShell reports as `$PSVersionTable.PSVersion` (5.1.x); the
/// file version of `powershell.exe` is the Windows build instead.
const WINDOWS_POWERSHELL_ENGINE_KEY: &str = r"SOFTWARE\Microsoft\PowerShell\3\PowerShellEngine";

/// Bounds on what one detection looks at, so a damaged environment cannot make it slow.
const MAX_PATH_DIRS: usize = 512;
const MAX_DISTRIBUTIONS: usize = 256;
/// The longest distribution name accepted from the registry. The name ends up in ids, in the
/// profile list, and on a command line, so only short plain names are taken.
const MAX_DISTRIBUTION_NAME: usize = 64;

/// `LxssDistributionStateInstalled` in `wslservice.idl`; other states are transient
/// (installing, uninstalling, converting, …) or invalid.
const LXSS_STATE_INSTALLED: u32 = 1;
/// Distributions that container tools register for their own use; they are not user shells.
const UTILITY_DISTRIBUTION_PREFIXES: [&str; 2] = ["docker-desktop", "rancher-desktop"];

/// Shown on a WSL1 distribution (spec §2.3: WSL1 is not a supported environment).
const NOTE_WSL1: &str = "WSL1 is not supported";
const NOTE_UNKNOWN_VERSION: &str = "Unknown WSL version";
const NOTE_UTILITY: &str = "Utility distribution";
const NOTE_DEFAULT: &str = "Default WSL distribution";

/// Order of the result: PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2, then WSL
/// distributions (the default distribution first, the rest by name).
pub(super) fn detect(sys: &dyn SystemView) -> Detection {
    let mut out = Collector::new(HostOs::Windows);
    let ctx = Ctx::new(sys);

    if let Some(program) = ctx.find_pwsh() {
        let mut profile = host_profile(
            "host:pwsh",
            "PowerShell",
            ShellFamily::Pwsh,
            ProfileSource::HostShell,
            program,
            &[],
        );
        profile.version = ctx.file_version(&profile.launch.program);
        out.push(profile);
    }
    if let Some(program) = ctx.find_windows_powershell() {
        let mut profile = host_profile(
            "host:powershell",
            "Windows PowerShell",
            ShellFamily::WindowsPowerShell,
            ProfileSource::HostShell,
            program,
            &[],
        );
        profile.version = ctx
            .string_value(RegHive::LocalMachine, WINDOWS_POWERSHELL_ENGINE_KEY, "PowerShellVersion")
            .and_then(|version| clean_version(&version))
            .or_else(|| ctx.file_version(&profile.launch.program));
        out.push(profile);
    }
    if let Some(program) = ctx.find_cmd() {
        let mut profile = host_profile(
            "host:cmd",
            "Command Prompt",
            ShellFamily::Cmd,
            ProfileSource::HostShell,
            program,
            &[],
        );
        profile.version = ctx.file_version(&profile.launch.program);
        out.push(profile);
    }
    if let Some(program) = ctx.find_git_bash(&mut out) {
        // A login shell, as Git for Windows starts it: `/etc/profile` sets up its PATH.
        let mut profile = host_profile(
            "host:git-bash",
            "Git Bash",
            ShellFamily::Bash,
            ProfileSource::GitBash,
            program,
            &["--login", "-i"],
        );
        profile.version = ctx.file_version(&profile.launch.program);
        out.push(profile);
    }
    if let Some(program) = ctx.find_msys2() {
        let mut profile = host_profile(
            "host:msys2",
            "MSYS2",
            ShellFamily::Bash,
            ProfileSource::Msys2,
            program,
            &["--login", "-i"],
        );
        // What `msys2_shell.cmd -ucrt64 -here` sets: the UCRT64 environment (MSYS2's default),
        // and a login shell that stays in the directory it was started in.
        profile.launch.env_overrides = vec![
            ("MSYSTEM".to_owned(), "UCRT64".to_owned()),
            ("CHERE_INVOKING".to_owned(), "1".to_owned()),
        ];
        out.push(profile);
    }
    wsl_distributions(sys, &mut out);

    // Spec §10.5: PowerShell 7 if installed, otherwise Windows PowerShell.
    out.finish(&["host:pwsh", "host:powershell"])
}

/// The form in which two Windows paths are compared: one separator, no verbatim prefix,
/// lower case.
pub(super) fn path_key(path: &str) -> String {
    let path = path.replace('/', "\\");
    path.strip_prefix(r"\\?\").unwrap_or(&path).to_lowercase()
}

/// A drive path (`X:\…` or `\\?\X:\…`), normalized to backslashes without a trailing separator.
/// `None`: empty, relative, a UNC path, or not a plain path (control characters, `.` or `..`
/// components). This check is syntactic: whether the drive is local is [`Ctx::on_local_drive`].
fn local_path(raw: &str) -> Option<String> {
    let path = raw.trim().trim_matches('"').trim().replace('/', "\\");
    let rest = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let bytes = rest.as_bytes();
    let has_drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if !has_drive || path.chars().any(char::is_control) {
        return None;
    }
    if rest.split('\\').any(|component| component == "." || component == "..") {
        return None;
    }
    let trimmed = path.trim_end_matches('\\');
    // `C:\` must keep its separator: `C:` alone means "the current directory on C:".
    Some(if trimmed.ends_with(':') { format!("{trimmed}\\") } else { trimmed.to_owned() })
}

fn join(dir: &str, rest: &str) -> String {
    if dir.ends_with('\\') { format!("{dir}{rest}") } else { format!("{dir}\\{rest}") }
}

/// Splits `dir\name` at the last separator.
fn split_last(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once('\\')
}

/// `dir` without the trailing components `suffix` (compared without case), for example
/// `C:\Git\usr\bin` without `usr\bin` is `C:\Git`.
fn strip_dir_suffix<'a>(dir: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = dir.len().checked_sub(suffix.len() + 1)?;
    let (root, tail) = (dir.get(..cut)?, dir.get(cut..)?);
    let matches = tail.starts_with('\\') && tail[1..].eq_ignore_ascii_case(suffix);
    (matches && !root.is_empty()).then_some(root)
}

/// The system facts every Windows rule needs, read once, and the only way these rules reach
/// the filesystem: every query is refused for a path that is not on a local drive.
struct Ctx<'a> {
    sys: &'a dyn SystemView,
    /// The directories on `PATH` that are on local drives, in order, without duplicates.
    path_dirs: Vec<String>,
    /// `%SystemRoot%`, for example `C:\Windows`.
    system_root: String,
    /// Whether each drive letter (`A` first) is local; asked at most once per letter.
    drives: RefCell<[Option<bool>; 26]>,
}

impl<'a> Ctx<'a> {
    fn new(sys: &'a dyn SystemView) -> Self {
        let mut ctx = Self {
            sys,
            path_dirs: Vec::new(),
            system_root: r"C:\Windows".to_owned(),
            drives: RefCell::new([None; 26]),
        };
        let mut path_dirs: Vec<String> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for dir in sys.env("PATH").unwrap_or_default().split(';').filter_map(local_path) {
            if path_dirs.len() == MAX_PATH_DIRS {
                break;
            }
            let key = path_key(&dir);
            if !seen.contains(&key) && ctx.on_local_drive(&dir) {
                seen.push(key);
                path_dirs.push(dir);
            }
        }
        ctx.path_dirs = path_dirs;
        if let Some(root) = ["SystemRoot", "windir"].iter().find_map(|name| ctx.env_dir(name)) {
            ctx.system_root = root;
        }
        ctx
    }

    /// True when `path` (a drive path, see [`local_path`]) is on a fixed local volume. This is
    /// asked before any filesystem query, because a query on a network drive can block.
    fn on_local_drive(&self, path: &str) -> bool {
        let rest = path.strip_prefix(r"\\?\").unwrap_or(path);
        let Some(letter) = rest.chars().next().filter(char::is_ascii_alphabetic) else {
            return false;
        };
        let letter = letter.to_ascii_uppercase();
        // The filter above makes `letter` one of `'A'..='Z'`, so the index is within 0..26.
        let index = usize::from(letter as u8 - b'A');
        let mut drives = self.drives.borrow_mut();
        *drives[index].get_or_insert_with(|| self.sys.is_local_drive(letter))
    }

    fn file_exists(&self, path: &str) -> bool {
        self.on_local_drive(path) && self.sys.file_exists(path)
    }

    fn dir_entries(&self, path: &str) -> Vec<String> {
        if self.on_local_drive(path) { self.sys.dir_entries(path) } else { Vec::new() }
    }

    /// A directory named by an environment variable, when it is a path on a local drive.
    fn env_dir(&self, name: &str) -> Option<String> {
        self.sys.env(name).as_deref().and_then(local_path).filter(|dir| self.on_local_drive(dir))
    }

    /// `%name%\rest` when that file exists.
    fn env_file(&self, name: &str, rest: &str) -> Option<String> {
        self.existing(join(&self.env_dir(name)?, rest))
    }

    fn existing(&self, path: String) -> Option<String> {
        self.file_exists(&path).then_some(path)
    }

    /// The first `PATH` directory that holds `file`.
    fn find_in_path(&self, file: &str) -> Option<String> {
        self.path_dirs.iter().find_map(|dir| self.existing(join(dir, file)))
    }

    fn file_version(&self, path: &str) -> Option<String> {
        if !self.on_local_drive(path) {
            return None;
        }
        self.sys.file_version(path).and_then(|version| clean_version(&version))
    }

    fn string_value(&self, hive: RegHive, key: &str, name: &str) -> Option<String> {
        match self.sys.registry_value(hive, key, name) {
            Some(RegValue::String(value)) => Some(value),
            _ => None,
        }
    }

    /// The Program Files directories, in the order they are probed, without duplicates.
    fn program_files_dirs(&self) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        for name in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(dir) = self.env_dir(name)
                && !dirs.iter().any(|known| path_key(known) == path_key(&dir))
            {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// Scoop's root: `%SCOOP%`, or `%USERPROFILE%\scoop`.
    fn scoop_app(&self, app: &str) -> Option<String> {
        let root =
            self.env_dir("SCOOP").or_else(|| Some(join(&self.env_dir("USERPROFILE")?, "scoop")))?;
        Some(join(&root, &format!(r"apps\{app}\current")))
    }

    /// PowerShell 7 (`pwsh.exe`). Probe order: `PATH` (what typing `pwsh` starts), the MSI
    /// location `%ProgramFiles%\PowerShell\<n>`, the Microsoft Store alias, the dotnet
    /// global-tools directory.
    fn find_pwsh(&self) -> Option<String> {
        self.find_in_path("pwsh.exe")
            .or_else(|| self.program_files_dirs().iter().find_map(|dir| self.msi_pwsh(dir)))
            .or_else(|| self.env_file("LOCALAPPDATA", r"Microsoft\WindowsApps\pwsh.exe"))
            .or_else(|| self.env_file("USERPROFILE", r".dotnet\tools\pwsh.exe"))
    }

    /// `<program files>\PowerShell\<n>\pwsh.exe`: a stable release before a preview
    /// (`<n>-preview`), a higher major version before a lower one.
    fn msi_pwsh(&self, program_files: &str) -> Option<String> {
        let base = join(program_files, "PowerShell");
        let mut versions: Vec<(bool, u32, String)> = self
            .dir_entries(&base)
            .into_iter()
            .filter_map(|name| {
                let lower = name.to_ascii_lowercase();
                let (digits, preview) = match lower.strip_suffix("-preview") {
                    Some(digits) => (digits, true),
                    None => (lower.as_str(), false),
                };
                let major: u32 = digits.parse().ok()?;
                Some((preview, major, name))
            })
            .collect();
        versions.sort_by(|a, b| (a.0, b.1, &a.2).cmp(&(b.0, a.1, &b.2)));
        versions
            .into_iter()
            .find_map(|(_, _, name)| self.existing(join(&join(&base, &name), "pwsh.exe")))
    }

    /// Windows PowerShell 5.1: its fixed location under the system directory, then `PATH`.
    fn find_windows_powershell(&self) -> Option<String> {
        self.existing(join(&self.system_root, r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .or_else(|| self.find_in_path("powershell.exe"))
    }

    /// cmd: `%ComSpec%` when it names a `cmd.exe`, then the system directory, then `PATH`.
    fn find_cmd(&self) -> Option<String> {
        let comspec = self.env_dir("ComSpec").filter(|path| {
            split_last(path).is_some_and(|(_, file)| file.eq_ignore_ascii_case("cmd.exe"))
        });
        comspec
            .and_then(|path| self.existing(path))
            .or_else(|| self.existing(join(&self.system_root, r"System32\cmd.exe")))
            .or_else(|| self.find_in_path("cmd.exe"))
    }

    /// Installation roots implied by a `bash.exe` on `PATH`: `<root>` for a `PATH` entry
    /// `<root>\bin` or `<root>\usr\bin`.
    ///
    /// A `bash.exe` on `PATH` is never a profile by itself. `%SystemRoot%\System32\bash.exe`
    /// and the Store alias `…\Microsoft\WindowsApps\bash.exe` are the WSL launcher, not a Bash;
    /// neither directory is a `bin` directory, so they yield no root, and a Bash profile is
    /// only ever `bin\bash.exe` or `usr\bin\bash.exe` under a root that the callers verify to
    /// be Git for Windows or MSYS2.
    fn path_bash_roots(&self) -> Vec<String> {
        let mut roots = Vec::new();
        for dir in &self.path_dirs {
            if let Some(root) =
                strip_dir_suffix(dir, r"usr\bin").or_else(|| strip_dir_suffix(dir, "bin"))
                && self.file_exists(&join(dir, "bash.exe"))
            {
                roots.push(root.to_owned());
            }
        }
        roots
    }

    /// Git Bash. Roots are probed in this order: the installer's registry `InstallPath`,
    /// `Git` under the Program Files directories and `%LOCALAPPDATA%\Programs`, Scoop, then
    /// installations visible through `PATH` (`<root>\cmd\git.exe`, or a `bash.exe` whose root
    /// is a Git for Windows root). `<root>\bin\bash.exe` is preferred: it is the launcher Git
    /// for Windows provides for terminals.
    fn find_git_bash(&self, out: &mut Collector) -> Option<String> {
        let mut roots: Vec<String> = Vec::new();
        for (hive, key) in GIT_KEYS {
            match self.sys.registry_value(hive, key, "InstallPath") {
                Some(RegValue::String(value)) => match local_path(&value) {
                    Some(root) if self.on_local_drive(&root) => roots.push(root),
                    Some(_) => out.warn(format!(
                        "{key}: InstallPath {value:?} is not on a local drive; ignored"
                    )),
                    None => out
                        .warn(format!("{key}: InstallPath {value:?} is not a local path; ignored")),
                },
                Some(_) => out.warn(format!("{key}: InstallPath is not a string; ignored")),
                None => {}
            }
        }
        roots.extend(self.program_files_dirs().iter().map(|dir| join(dir, "Git")));
        roots.extend(self.env_dir("LOCALAPPDATA").map(|dir| join(&dir, r"Programs\Git")));
        roots.extend(self.scoop_app("git"));
        for dir in &self.path_dirs {
            if let Some(root) = strip_dir_suffix(dir, "cmd")
                && self.file_exists(&join(dir, "git.exe"))
            {
                roots.push(root.to_owned());
            }
        }
        roots.extend(self.path_bash_roots().into_iter().filter(|root| {
            self.file_exists(&join(root, r"cmd\git.exe"))
                || self.file_exists(&join(root, "git-bash.exe"))
        }));
        roots.iter().find_map(|root| self.bash_in(root, &[r"bin\bash.exe", r"usr\bin\bash.exe"]))
    }

    /// MSYS2 (`<root>\usr\bin\bash.exe`). Roots: the installer's default `msys64` on the
    /// system drive, Scoop, then a `bash.exe` on `PATH` whose root has `msys2_shell.cmd`.
    fn find_msys2(&self) -> Option<String> {
        let mut roots: Vec<String> = Vec::new();
        // `%SystemDrive%` is a bare drive (`C:`), which is not a path by itself.
        roots.extend(self.sys.env("SystemDrive").and_then(|drive| {
            local_path(&format!("{}\\msys64", drive.trim().trim_end_matches(['\\', '/'])))
        }));
        roots.push(r"C:\msys64".to_owned());
        roots.extend(self.scoop_app("msys2"));
        roots.extend(
            self.path_bash_roots()
                .into_iter()
                .filter(|root| self.file_exists(&join(root, "msys2_shell.cmd"))),
        );
        roots.iter().find_map(|root| self.bash_in(root, &[r"usr\bin\bash.exe"]))
    }

    /// The first of `root\<candidate>` that exists.
    fn bash_in(&self, root: &str, candidates: &[&str]) -> Option<String> {
        candidates.iter().find_map(|candidate| self.existing(join(root, candidate)))
    }
}

/// The WSL version a registration names (`LXSS_DISTRO_VERSION_*` in `wslservice.idl`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum WslVersion {
    /// Version 2: a supported execution environment (spec §3.1).
    Two,
    /// Version 1, or the legacy (version 0) registration: not supported (spec §2.3).
    One,
    /// A value this code does not know.
    Unknown,
}

struct Distribution {
    name: String,
    version: WslVersion,
    /// The registered state when it is not "installed".
    odd_state: Option<String>,
    is_default: bool,
}

/// The installed WSL distributions (spec §6.10 "Discovery"): `wsl.exe --list --verbose`, with
/// the per-user `Lxss` key as fallback.
///
/// Every WSL2 distribution becomes a profile (F-043). WSL1 distributions, utility
/// distributions, and registrations that are not in the installed state are listed hidden.
/// No `Lxss` key, or one without registrations, means this user has no distribution: no
/// profiles, no warning, and `wsl.exe` is not run. Otherwise `wsl.exe` lists them; when it
/// fails, times out, or lists nothing, the `Lxss` key does, with a warning.
fn wsl_distributions(sys: &dyn SystemView, out: &mut Collector) {
    let Some(guids) = sys.registry_subkeys(RegHive::CurrentUser, LXSS_KEY) else { return };
    if guids.is_empty() {
        return;
    }
    let why = match sys.wsl_list() {
        WslListing::Output(bytes) => match wsl_list::parse(&bytes) {
            Some(listed) => {
                listed_distributions(listed, out);
                return;
            }
            None => Some("printed no distribution".to_owned()),
        },
        WslListing::Failed(why) => Some(format!("failed ({why})")),
        WslListing::TimedOut => Some("did not answer in time".to_owned()),
        WslListing::NotRun => None,
    };
    if let Some(why) = why {
        out.warn(format!("wsl.exe --list --verbose {why}; the distributions are read from Lxss"));
    }
    registered_distributions(guids, sys, out);
}

/// The distributions `wsl.exe --list --verbose` printed (spec §6.10): names checked as the
/// registry's are, the default (`*`) first.
fn listed_distributions(listed: Vec<wsl_list::Listed>, out: &mut Collector) {
    let mut distributions: Vec<Distribution> = Vec::new();
    for found in listed.into_iter().take(MAX_DISTRIBUTIONS) {
        if !is_distribution_name(&found.name) {
            out.warn("wsl.exe --list --verbose: an unusable distribution name; skipped".to_owned());
            continue;
        }
        if distributions.iter().any(|known| known.name.eq_ignore_ascii_case(&found.name)) {
            continue;
        }
        let version = match found.version {
            2 => WslVersion::Two,
            0 | 1 => WslVersion::One,
            _ => WslVersion::Unknown,
        };
        distributions.push(Distribution {
            name: found.name,
            version,
            odd_state: None,
            is_default: found.is_default,
        });
    }
    distributions.sort_by_key(|d| (!d.is_default, d.name.to_lowercase(), d.name.clone()));
    for distribution in distributions {
        out.push(wsl_profile(distribution));
    }
}

/// Lists the distributions registered under the per-user `Lxss` key (`guids` are its subkeys;
/// spec §6.10 "Discovery", the fallback).
fn registered_distributions(mut guids: Vec<String>, sys: &dyn SystemView, out: &mut Collector) {
    guids.sort_by_key(|guid| (guid.to_lowercase(), guid.clone()));
    guids.dedup_by_key(|guid| guid.to_lowercase());
    if guids.len() > MAX_DISTRIBUTIONS {
        out.warn(format!(
            "Lxss: {} registrations; only the first {MAX_DISTRIBUTIONS} are read",
            guids.len()
        ));
        guids.truncate(MAX_DISTRIBUTIONS);
    }

    let default_guid =
        match sys.registry_value(RegHive::CurrentUser, LXSS_KEY, "DefaultDistribution") {
            Some(RegValue::String(guid)) if !guid.trim().is_empty() => {
                Some(guid.trim().to_lowercase())
            }
            Some(RegValue::String(_)) | None => None,
            Some(_) => {
                out.warn("Lxss: DefaultDistribution is not a string; ignored".to_owned());
                None
            }
        };

    let mut distributions: Vec<Distribution> = Vec::new();
    let mut default_seen = false;
    for guid in &guids {
        let key = format!("{LXSS_KEY}\\{guid}");
        let value = |name: &str| sys.registry_value(RegHive::CurrentUser, &key, name);
        // Registry text is never repeated raw in a warning: the subkey name is reduced to
        // plain characters, and a rejected distribution name is not repeated at all.
        let shown = plain(guid);

        let name = match value("DistributionName") {
            Some(RegValue::String(name)) if is_distribution_name(&name) => name,
            Some(RegValue::String(_)) => {
                out.warn(format!("Lxss\\{shown}: unusable DistributionName; skipped"));
                continue;
            }
            Some(_) => {
                out.warn(format!("Lxss\\{shown}: DistributionName is not a string; skipped"));
                continue;
            }
            None => {
                out.warn(format!("Lxss\\{shown}: no DistributionName; skipped"));
                continue;
            }
        };
        // WSL matches distribution names without case, so two registrations of one name
        // cannot both be started by name.
        if distributions.iter().any(|known| known.name.eq_ignore_ascii_case(&name)) {
            out.warn(format!("Lxss\\{shown}: distribution {name} is registered twice; skipped"));
            continue;
        }

        let version = match value("Version") {
            // The WSL service reads a missing value as the current version, which is 2.
            None | Some(RegValue::Dword(2)) => WslVersion::Two,
            Some(RegValue::Dword(0 | 1)) => WslVersion::One,
            Some(RegValue::Dword(other)) => {
                out.warn(format!("Lxss\\{shown}: unknown WSL version {other} for {name}"));
                WslVersion::Unknown
            }
            Some(_) => {
                out.warn(format!("Lxss\\{shown}: Version of {name} is not a number"));
                WslVersion::Unknown
            }
        };
        let odd_state = match value("State") {
            Some(RegValue::Dword(LXSS_STATE_INSTALLED)) => None,
            Some(RegValue::Dword(state)) => Some(format!("state {state}")),
            // The WSL service reads a missing value as "invalid".
            None => Some("no state".to_owned()),
            Some(_) => {
                out.warn(format!("Lxss\\{shown}: State of {name} is not a number"));
                Some("unreadable state".to_owned())
            }
        };
        let is_default = default_guid.as_deref() == Some(guid.to_lowercase().as_str());
        default_seen |= is_default;
        distributions.push(Distribution { name, version, odd_state, is_default });
    }
    if let Some(guid) = default_guid
        && !default_seen
    {
        out.warn(format!(
            "Lxss: DefaultDistribution {} is not a usable registration",
            plain(&guid)
        ));
    }

    distributions.sort_by_key(|d| (!d.is_default, d.name.to_lowercase(), d.name.clone()));
    for distribution in distributions {
        out.push(wsl_profile(distribution));
    }
}

/// A distribution name taken from the registry: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting
/// with `-` or `.`.
///
/// The registry is not trusted to hold a sane name, and the name is shown in the profile list,
/// used in ids, and later passed on a command line. So no spaces, no control, formatting, or
/// bidirectional characters (which can make a list entry read as something else), and no
/// leading `-` (which a command line would read as an option).
fn is_distribution_name(name: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    !name.is_empty()
        && name.len() <= MAX_DISTRIBUTION_NAME
        && name.chars().all(allowed)
        && !name.starts_with(['-', '.'])
}

/// Registry text reduced to something safe to put in a warning: plain ASCII letters, digits,
/// and `{ } - . _`; anything else becomes `?`, and long text is cut.
fn plain(text: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '{' | '}' | '-' | '.' | '_');
    text.chars().take(40).map(|c| if allowed(c) { c } else { '?' }).collect()
}

fn wsl_profile(distribution: Distribution) -> DetectedProfile {
    let Distribution { name, version, odd_state, is_default } = distribution;
    let lower = name.to_lowercase();
    let utility = UTILITY_DISTRIBUTION_PREFIXES.iter().any(|prefix| lower.starts_with(prefix));
    let hidden = utility || version != WslVersion::Two || odd_state.is_some();
    let note = match (version, odd_state) {
        (WslVersion::One, _) => Some(NOTE_WSL1.to_owned()),
        (WslVersion::Unknown, _) => Some(NOTE_UNKNOWN_VERSION.to_owned()),
        (WslVersion::Two, Some(state)) => Some(format!("Not installed ({state})")),
        (WslVersion::Two, None) if utility => Some(NOTE_UTILITY.to_owned()),
        (WslVersion::Two, None) if is_default => Some(NOTE_DEFAULT.to_owned()),
        (WslVersion::Two, None) => None,
    };
    DetectedProfile {
        id: format!("wsl:{name}"),
        name: format!("{name} (WSL)"),
        // The distribution's shell is read inside the distribution (spec §6.8), not assumed.
        family: ShellFamily::Other,
        source: ProfileSource::Wsl,
        launch: LaunchSpec {
            env: ExecEnv::Wsl { distro: name },
            program: String::new(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        version: None,
        hidden,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_paths_are_normalized_and_everything_else_is_rejected() {
        assert_eq!(local_path(r"C:\Tools\"), Some(r"C:\Tools".to_owned()));
        assert_eq!(local_path(r#" "C:/Program Files/Git" "#), Some(r"C:\Program Files\Git".into()));
        assert_eq!(local_path(r"c:\"), Some(r"c:\".to_owned()));
        assert_eq!(local_path(r"\\?\D:\x"), Some(r"\\?\D:\x".to_owned()));
        for rejected in [
            "",
            "   ",
            "tools",
            r".\tools",
            "C:",
            "C:tools",
            r"\tools",
            r"\\server\share\bin",
            r"\\?\UNC\server\share",
            r"C:\a\..\b",
            r"C:\a\.\b",
            "C:\\a\u{0}b",
            "C:\\a\nb",
        ] {
            assert_eq!(local_path(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn path_keys_ignore_case_separator_and_verbatim_prefix() {
        assert_eq!(path_key(r"\\?\C:\Program Files\Git"), path_key("c:/program files/git"));
        assert_ne!(path_key(r"C:\Git"), path_key(r"D:\Git"));
    }

    #[test]
    fn directory_suffixes_are_stripped_by_whole_components() {
        assert_eq!(strip_dir_suffix(r"C:\Git\usr\bin", r"usr\bin"), Some(r"C:\Git"));
        assert_eq!(strip_dir_suffix(r"C:\Git\BIN", "bin"), Some(r"C:\Git"));
        assert_eq!(strip_dir_suffix(r"C:\Git\sbin", "bin"), None);
        assert_eq!(strip_dir_suffix(r"C:\Git", "cmd"), None);
        assert_eq!(strip_dir_suffix("bin", "bin"), None);
        assert_eq!(strip_dir_suffix(r"C:\é\bin", "bin"), Some(r"C:\é"));
    }

    #[test]
    fn distribution_names_are_short_plain_ascii() {
        for good in ["Ubuntu", "Ubuntu-24.04", "docker-desktop", "my_distro", "a", "9front"] {
            assert!(is_distribution_name(good), "{good:?}");
        }
        assert!(is_distribution_name(&"x".repeat(MAX_DISTRIBUTION_NAME)));
        for bad in [
            "",
            " Ubuntu",
            "Ubuntu ",
            "Ubuntu LTS",
            "Ubu\nntu",
            "Ubu\u{0}ntu",
            // An option, a hidden name, and a relative path, if read by something else.
            "-d",
            "--exec",
            ".hidden",
            "..",
            // Bidirectional and zero-width formatting, and look-alike letters.
            "Ubu\u{202e}utn",
            "Ubuntu\u{200b}",
            "Ubuntu\u{feff}",
            "Ubunt\u{0443}",
            // Shell and path punctuation.
            "a/b",
            "a\\b",
            "a;b",
            "a\"b",
            "$(x)",
        ] {
            assert!(!is_distribution_name(bad), "{bad:?}");
        }
        assert!(!is_distribution_name(&"x".repeat(MAX_DISTRIBUTION_NAME + 1)));
    }

    #[test]
    fn registry_text_in_warnings_is_reduced_to_plain_characters() {
        assert_eq!(plain("{1165c548-f820-4a1d}"), "{1165c548-f820-4a1d}");
        assert_eq!(plain("a\u{202e}b\nc d\\e"), "a?b?c?d?e");
        assert_eq!(plain(&"x".repeat(100)).len(), 40);
    }
}
