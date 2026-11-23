//! Rules of `console_platform::profiles::detect_with` (spec §10.5 "Profiles", §6.8
//! "Discovery", F-043), exercised on every host through a fake `SystemView`: the Windows rules
//! run on Linux and macOS and the reverse (spec §11.1 rule 3).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use console_domain::ExecEnv;
use console_platform::profiles::{
    DetectedProfile, Detection, HostOs, ProfileSource, RegHive, RegValue, ShellFamily, SystemView,
    WslListing, detect_with,
};
use proptest::prelude::*;

const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
const GIT_KEY: &str = r"SOFTWARE\GitForWindows";
const GIT_KEY_32: &str = r"SOFTWARE\WOW6432Node\GitForWindows";

const WINPS: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
const CMD: &str = r"C:\Windows\System32\cmd.exe";
const WSL_LAUNCHER: &str = r"C:\Windows\System32\bash.exe";
const WSL_ALIAS: &str = r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\bash.exe";
const PWSH_MSI: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";
const PWSH_STORE: &str = r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\pwsh.exe";
const PWSH_DOTNET: &str = r"C:\Users\u\.dotnet\tools\pwsh.exe";
const GIT_BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
const MSYS2_BASH: &str = r"C:\msys64\usr\bin\bash.exe";

const GUID_A: &str = "{11111111-1111-1111-1111-111111111111}";
const GUID_B: &str = "{22222222-2222-2222-2222-22222222abcd}";
const GUID_C: &str = "{33333333-3333-3333-3333-333333333333}";

/// An in-memory system. On Windows, names and paths compare without case, as they do there.
#[derive(Debug, Clone, Default)]
struct Fake {
    windows: bool,
    /// Every file exists (property tests only).
    all_files: bool,
    env: BTreeMap<String, String>,
    files: BTreeSet<String>,
    dirs: BTreeMap<String, Vec<String>>,
    versions: BTreeMap<String, String>,
    values: BTreeMap<(RegHive, String, String), RegValue>,
    subkeys: BTreeMap<(RegHive, String), Vec<String>>,
    passwd: Option<String>,
    etc_shells: Option<String>,
    /// Drive letters (upper case) that are not fixed local volumes: mapped network drives,
    /// removable drives, letters without a volume. Every other letter is local.
    remote_drives: BTreeSet<char>,
    /// Every path asked about (existence, directory listing, version), in order.
    probed: RefCell<Vec<String>>,
    /// What `wsl.exe --list --verbose` gives; `None`: not run.
    wsl_list: Option<WslListing>,
    /// How often `wsl.exe --list --verbose` was run.
    wsl_runs: RefCell<usize>,
    /// Every drive letter asked about, in order.
    drives_asked: RefCell<Vec<char>>,
}

impl Fake {
    /// A Windows machine with the standard directories and nothing installed.
    fn windows() -> Self {
        Fake { windows: true, ..Fake::default() }
            .env("SystemRoot", r"C:\Windows")
            .env("SystemDrive", "C:")
            .env("ComSpec", CMD)
            .env("ProgramFiles", r"C:\Program Files")
            .env("ProgramW6432", r"C:\Program Files")
            .env("ProgramFiles(x86)", r"C:\Program Files (x86)")
            .env("LOCALAPPDATA", r"C:\Users\u\AppData\Local")
            .env("USERPROFILE", r"C:\Users\u")
            .env(
                "PATH",
                r"C:\Windows\System32;C:\Windows;C:\Users\u\AppData\Local\Microsoft\WindowsApps",
            )
    }

    /// A Unix machine with a usual `PATH` and nothing installed.
    fn unix() -> Self {
        Fake::default().env("PATH", "/usr/local/bin:/usr/bin:/bin")
    }

    fn key(&self, text: &str) -> String {
        if self.windows { text.to_lowercase() } else { text.to_owned() }
    }

    fn env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(self.key(name), value.to_owned());
        self
    }

    fn without_env(mut self, name: &str) -> Self {
        self.env.remove(&self.key(name));
        self
    }

    fn file(mut self, path: &str) -> Self {
        self.files.insert(self.key(path));
        self
    }

    fn files(self, paths: &[&str]) -> Self {
        paths.iter().fold(self, |fake, path| fake.file(path))
    }

    fn dir(mut self, parent: &str, names: &[&str]) -> Self {
        self.dirs.insert(self.key(parent), names.iter().map(|name| (*name).to_owned()).collect());
        self
    }

    fn version(mut self, path: &str, version: &str) -> Self {
        self.versions.insert(self.key(path), version.to_owned());
        self
    }

    fn value(mut self, hive: RegHive, key: &str, name: &str, value: RegValue) -> Self {
        self.values.insert((hive, self.key(key), self.key(name)), value);
        self
    }

    fn string(self, hive: RegHive, key: &str, name: &str, value: &str) -> Self {
        self.value(hive, key, name, RegValue::String(value.to_owned()))
    }

    fn subkeys(mut self, hive: RegHive, key: &str, names: &[&str]) -> Self {
        self.subkeys
            .insert((hive, self.key(key)), names.iter().map(|name| (*name).to_owned()).collect());
        self
    }

    /// Registers WSL distributions the way the WSL service does: `(guid, name, version)`,
    /// all in the installed state.
    fn distros(self, distros: &[(&str, &str, u32)]) -> Self {
        let guids: Vec<&str> = distros.iter().map(|(guid, ..)| *guid).collect();
        distros.iter().fold(
            self.subkeys(RegHive::CurrentUser, LXSS, &guids),
            |fake, (guid, name, version)| {
                let key = format!("{LXSS}\\{guid}");
                fake.string(RegHive::CurrentUser, &key, "DistributionName", name)
                    .value(RegHive::CurrentUser, &key, "Version", RegValue::Dword(*version))
                    .value(RegHive::CurrentUser, &key, "State", RegValue::Dword(1))
            },
        )
    }

    fn default_distro(self, guid: &str) -> Self {
        self.string(RegHive::CurrentUser, LXSS, "DefaultDistribution", guid)
    }

    /// What `wsl.exe --list --verbose` gives on this machine.
    fn listing(mut self, listing: WslListing) -> Self {
        self.wsl_list = Some(listing);
        self
    }

    fn passwd(mut self, shell: &str) -> Self {
        self.passwd = Some(shell.to_owned());
        self
    }

    fn etc_shells(mut self, text: &str) -> Self {
        self.etc_shells = Some(text.to_owned());
        self
    }

    fn remote_drive(mut self, letter: char) -> Self {
        self.remote_drives.insert(letter.to_ascii_uppercase());
        self
    }

    /// The drive letter of a Windows drive path, upper case.
    fn drive_of(path: &str) -> Option<char> {
        let rest = path.strip_prefix(r"\\?\").unwrap_or(path);
        let mut chars = rest.chars();
        let letter = chars.next().filter(char::is_ascii_alphabetic)?;
        (chars.next() == Some(':')).then(|| letter.to_ascii_uppercase())
    }

    /// True when `path` is on a drive this fake calls remote.
    fn on_remote_drive(&self, path: &str) -> bool {
        Fake::drive_of(path).is_some_and(|letter| self.remote_drives.contains(&letter))
    }
}

impl SystemView for Fake {
    fn env(&self, name: &str) -> Option<String> {
        self.env.get(&self.key(name)).cloned()
    }

    fn file_exists(&self, path: &str) -> bool {
        self.probed.borrow_mut().push(path.to_owned());
        self.all_files || self.files.contains(&self.key(path))
    }

    fn dir_entries(&self, path: &str) -> Vec<String> {
        self.probed.borrow_mut().push(path.to_owned());
        self.dirs.get(&self.key(path)).cloned().unwrap_or_default()
    }

    fn file_version(&self, path: &str) -> Option<String> {
        self.probed.borrow_mut().push(path.to_owned());
        self.versions.get(&self.key(path)).cloned()
    }

    fn is_local_drive(&self, letter: char) -> bool {
        self.drives_asked.borrow_mut().push(letter);
        self.windows && letter.is_ascii_uppercase() && !self.remote_drives.contains(&letter)
    }

    fn registry_value(&self, hive: RegHive, key: &str, name: &str) -> Option<RegValue> {
        self.values.get(&(hive, self.key(key), self.key(name))).cloned()
    }

    fn registry_subkeys(&self, hive: RegHive, key: &str) -> Option<Vec<String>> {
        self.subkeys.get(&(hive, self.key(key))).cloned()
    }

    fn passwd_shell(&self) -> Option<String> {
        self.passwd.clone()
    }

    fn wsl_list(&self) -> WslListing {
        *self.wsl_runs.borrow_mut() += 1;
        self.wsl_list.clone().unwrap_or(WslListing::NotRun)
    }

    fn etc_shells(&self) -> Option<String> {
        self.etc_shells.clone()
    }
}

fn windows(fake: &Fake) -> Detection {
    detect_with(fake, HostOs::Windows)
}

fn ids(detection: &Detection) -> Vec<&str> {
    detection.profiles.iter().map(|profile| profile.id.as_str()).collect()
}

fn profile<'a>(detection: &'a Detection, id: &str) -> &'a DetectedProfile {
    detection
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .unwrap_or_else(|| panic!("no profile {id}: {:?}", ids(detection)))
}

fn program<'a>(detection: &'a Detection, id: &str) -> &'a str {
    profile(detection, id).launch.program.as_str()
}

fn no_warnings(detection: &Detection) {
    assert!(detection.warnings.is_empty(), "unexpected warnings: {:?}", detection.warnings);
}

fn one_warning_about(detection: &Detection, needle: &str) {
    assert_eq!(detection.warnings.len(), 1, "{:?}", detection.warnings);
    assert!(detection.warnings[0].contains(needle), "{:?}", detection.warnings);
}

/// A Windows machine with every shell spec §10.5 names.
fn windows_with_everything() -> Fake {
    Fake::windows()
        .files(&[PWSH_MSI, WINPS, CMD, GIT_BASH, MSYS2_BASH, WSL_LAUNCHER, WSL_ALIAS])
        .dir(r"C:\Program Files\PowerShell", &["7"])
        .version(PWSH_MSI, "7.5.1")
        .version(WINPS, "10.0.19041.3996")
        .version(CMD, "10.0.19041.4355")
        .version(GIT_BASH, "2.42.0.2")
        .string(
            RegHive::LocalMachine,
            r"SOFTWARE\Microsoft\PowerShell\3\PowerShellEngine",
            "PowerShellVersion",
            "5.1.19041.1",
        )
        .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"C:\Program Files\Git")
        .distros(&[(GUID_A, "Ubuntu", 2), (GUID_B, "Debian", 2)])
        .default_distro(GUID_A)
}

// --- Windows: host shells (spec §10.5) ---------------------------------------------------

#[test]
fn windows_with_every_shell_lists_them_in_order_and_defaults_to_powershell_7() {
    let detection = windows(&windows_with_everything());
    assert_eq!(
        ids(&detection),
        [
            "host:pwsh",
            "host:powershell",
            "host:cmd",
            "host:git-bash",
            "host:msys2",
            "wsl:Ubuntu",
            "wsl:Debian"
        ]
    );
    assert_eq!(detection.default_id.as_deref(), Some("host:pwsh"));
    no_warnings(&detection);

    let expected = [
        ("host:pwsh", "PowerShell", ShellFamily::Pwsh, ProfileSource::HostShell, PWSH_MSI),
        (
            "host:powershell",
            "Windows PowerShell",
            ShellFamily::WindowsPowerShell,
            ProfileSource::HostShell,
            WINPS,
        ),
        ("host:cmd", "Command Prompt", ShellFamily::Cmd, ProfileSource::HostShell, CMD),
        ("host:git-bash", "Git Bash", ShellFamily::Bash, ProfileSource::GitBash, GIT_BASH),
        ("host:msys2", "MSYS2", ShellFamily::Bash, ProfileSource::Msys2, MSYS2_BASH),
    ];
    for (id, name, family, source, program) in expected {
        let found = profile(&detection, id);
        assert_eq!(found.name, name);
        assert_eq!(found.family, family, "{id}");
        assert_eq!(found.source, source, "{id}");
        assert_eq!(found.launch.env, ExecEnv::Host, "{id}");
        assert_eq!(found.launch.program, program, "{id}");
        assert_eq!(found.launch.cwd, None, "{id}");
        assert!(!found.hidden, "{id}");
        assert_eq!(found.note, None, "{id}");
    }

    // PowerShell and cmd start without arguments; the Bashes start as login shells.
    for id in ["host:pwsh", "host:powershell", "host:cmd"] {
        assert!(profile(&detection, id).launch.args.is_empty(), "{id}");
        assert!(profile(&detection, id).launch.env_overrides.is_empty(), "{id}");
    }
    assert_eq!(profile(&detection, "host:git-bash").launch.args, ["--login", "-i"]);
    assert!(profile(&detection, "host:git-bash").launch.env_overrides.is_empty());
    assert_eq!(profile(&detection, "host:msys2").launch.args, ["--login", "-i"]);
    assert_eq!(
        profile(&detection, "host:msys2").launch.env_overrides,
        [
            ("MSYSTEM".to_owned(), "UCRT64".to_owned()),
            ("CHERE_INVOKING".to_owned(), "1".to_owned())
        ]
    );

    // Versions come from metadata only. Windows PowerShell reports its engine version, not
    // the Windows build its file carries.
    assert_eq!(profile(&detection, "host:pwsh").version.as_deref(), Some("7.5.1"));
    assert_eq!(profile(&detection, "host:powershell").version.as_deref(), Some("5.1.19041.1"));
    assert_eq!(profile(&detection, "host:cmd").version.as_deref(), Some("10.0.19041.4355"));
    assert_eq!(profile(&detection, "host:git-bash").version.as_deref(), Some("2.42.0.2"));
    assert_eq!(profile(&detection, "host:msys2").version, None);
}

#[test]
fn windows_with_no_shell_finds_nothing_and_has_no_default() {
    let detection = windows(&Fake::windows());
    assert!(detection.profiles.is_empty());
    assert_eq!(detection.default_id, None);
    no_warnings(&detection);

    // Not even the environment: nothing to probe, nothing found, no panic.
    let detection = windows(&Fake { windows: true, ..Fake::default() });
    assert!(detection.profiles.is_empty());
    assert_eq!(detection.default_id, None);
    no_warnings(&detection);
}

#[test]
fn windows_without_powershell_7_defaults_to_windows_powershell() {
    let detection = windows(&Fake::windows().files(&[WINPS, CMD]));
    assert_eq!(ids(&detection), ["host:powershell", "host:cmd"]);
    assert_eq!(detection.default_id.as_deref(), Some("host:powershell"));
    no_warnings(&detection);
    // Without the engine key the file's own version is the only metadata.
    let detection = windows(&Fake::windows().file(WINPS).version(WINPS, "10.0.19041.3996"));
    assert_eq!(profile(&detection, "host:powershell").version.as_deref(), Some("10.0.19041.3996"));
}

#[test]
fn windows_without_any_powershell_still_opens_a_shell_and_says_so() {
    let detection = windows(&Fake::windows().files(&[CMD, GIT_BASH]));
    assert_eq!(ids(&detection), ["host:cmd", "host:git-bash"]);
    assert_eq!(detection.default_id.as_deref(), Some("host:cmd"));
    one_warning_about(&detection, "host:cmd");
}

#[test]
fn powershell_7_is_found_at_each_probe_location() {
    let cases: [(&str, Fake, &str); 7] = [
        (
            "PATH",
            Fake::windows()
                .env("PATH", r"C:\Windows;D:\Tools\pwsh")
                .file(r"D:\Tools\pwsh\pwsh.exe"),
            r"D:\Tools\pwsh\pwsh.exe",
        ),
        (
            "MSI location",
            Fake::windows().dir(r"C:\Program Files\PowerShell", &["7"]).file(PWSH_MSI),
            PWSH_MSI,
        ),
        (
            "MSI location, 32-bit",
            Fake::windows()
                .dir(r"C:\Program Files (x86)\PowerShell", &["7"])
                .file(r"C:\Program Files (x86)\PowerShell\7\pwsh.exe"),
            r"C:\Program Files (x86)\PowerShell\7\pwsh.exe",
        ),
        (
            "MSI location seen from a 32-bit process",
            Fake::windows()
                .env("ProgramFiles", r"C:\Program Files (x86)")
                .dir(r"C:\Program Files\PowerShell", &["7"])
                .file(PWSH_MSI),
            PWSH_MSI,
        ),
        // The alias directory is on PATH on a real machine; the dedicated probe must work
        // without that.
        ("Store alias", Fake::windows().env("PATH", r"C:\Windows").file(PWSH_STORE), PWSH_STORE),
        ("Store alias through PATH", Fake::windows().file(PWSH_STORE), PWSH_STORE),
        ("dotnet global tool", Fake::windows().file(PWSH_DOTNET), PWSH_DOTNET),
    ];
    for (case, fake, expected) in cases {
        let detection = windows(&fake);
        assert_eq!(ids(&detection), ["host:pwsh"], "{case}");
        assert_eq!(program(&detection, "host:pwsh"), expected, "{case}");
        assert_eq!(detection.default_id.as_deref(), Some("host:pwsh"), "{case}");
        no_warnings(&detection);
    }
}

#[test]
fn powershell_7_probe_order_is_path_then_msi_then_store_then_dotnet() {
    let everywhere = Fake::windows()
        .env("PATH", r"C:\Windows;D:\Tools\pwsh")
        .dir(r"C:\Program Files\PowerShell", &["7"])
        .files(&[r"D:\Tools\pwsh\pwsh.exe", PWSH_MSI, PWSH_STORE, PWSH_DOTNET]);
    assert_eq!(program(&windows(&everywhere), "host:pwsh"), r"D:\Tools\pwsh\pwsh.exe");

    let without_path = everywhere.clone().env("PATH", r"C:\Windows");
    assert_eq!(program(&windows(&without_path), "host:pwsh"), PWSH_MSI);

    let mut without_msi = without_path.clone();
    without_msi.files.remove(&PWSH_MSI.to_lowercase());
    assert_eq!(program(&windows(&without_msi), "host:pwsh"), PWSH_STORE);

    let mut without_store = without_msi.clone();
    without_store.files.remove(&PWSH_STORE.to_lowercase());
    assert_eq!(program(&windows(&without_store), "host:pwsh"), PWSH_DOTNET);

    // One profile however many installations exist.
    assert_eq!(ids(&windows(&everywhere)), ["host:pwsh"]);
}

#[test]
fn powershell_msi_versions_prefer_stable_then_newest() {
    let base = r"C:\Program Files\PowerShell";
    let pwsh = |version: &str| format!(r"{base}\{version}\pwsh.exe");
    let installed = |versions: &[&str]| {
        versions
            .iter()
            .fold(Fake::windows().dir(base, versions), |fake, version| fake.file(&pwsh(version)))
    };

    let detection = windows(&installed(&["6", "7-preview", "7", "Modules"]));
    assert_eq!(program(&detection, "host:pwsh"), pwsh("7"));
    let detection = windows(&installed(&["7", "8"]));
    assert_eq!(program(&detection, "host:pwsh"), pwsh("8"));
    let detection = windows(&installed(&["7-preview", "8-preview"]));
    assert_eq!(program(&detection, "host:pwsh"), pwsh("8-preview"));
    let detection = windows(&installed(&["6", "7-preview"]));
    assert_eq!(program(&detection, "host:pwsh"), pwsh("6"));

    // A version directory without the executable (a broken uninstall) is passed over, and
    // directories that are not versions are never probed.
    let fake = Fake::windows().dir(base, &["8", "7", "Modules"]).file(&pwsh("7"));
    let detection = windows(&fake);
    assert_eq!(program(&detection, "host:pwsh"), pwsh("7"));
    assert!(!fake.probed.borrow().iter().any(|path| path.contains("Modules")));
}

#[test]
fn cmd_comes_from_comspec_only_when_comspec_is_cmd() {
    let other = r"D:\Alt\cmd.exe";
    let detection = windows(&Fake::windows().env("ComSpec", other).files(&[other, CMD]));
    assert_eq!(program(&detection, "host:cmd"), other);

    // ComSpec may name another command interpreter; that is not cmd.
    let tcc = r"C:\Program Files\JPSoft\TCC\tcc.exe";
    let detection = windows(&Fake::windows().env("ComSpec", tcc).files(&[tcc, CMD]));
    assert_eq!(program(&detection, "host:cmd"), CMD);

    let detection = windows(&Fake::windows().without_env("ComSpec").file(CMD));
    assert_eq!(program(&detection, "host:cmd"), CMD);

    // A stale ComSpec falls back to the system directory.
    let detection = windows(&Fake::windows().env("ComSpec", other).file(CMD));
    assert_eq!(program(&detection, "host:cmd"), CMD);
}

#[test]
fn system_root_comes_from_the_environment_with_a_fallback() {
    let moved = r"D:\WinNT\System32\WindowsPowerShell\v1.0\powershell.exe";
    let fake = Fake::windows().env("SystemRoot", r"D:\WinNT").without_env("ComSpec");
    let detection = windows(&fake.files(&[moved, r"D:\WinNT\System32\cmd.exe"]));
    assert_eq!(program(&detection, "host:powershell"), moved);
    assert_eq!(program(&detection, "host:cmd"), r"D:\WinNT\System32\cmd.exe");

    let bare = Fake { windows: true, ..Fake::default() }.files(&[WINPS, CMD]);
    assert_eq!(ids(&windows(&bare)), ["host:powershell", "host:cmd"]);
}

// --- Windows: Git Bash, MSYS2, and the WSL launcher --------------------------------------

#[test]
fn git_bash_is_found_through_the_registry() {
    let custom = r"D:\Dev\Git\bin\bash.exe";
    for (hive, key) in [
        (RegHive::LocalMachine, GIT_KEY),
        (RegHive::LocalMachine, GIT_KEY_32),
        (RegHive::CurrentUser, GIT_KEY),
    ] {
        // The installer writes the path with or without a trailing separator.
        for install_path in [r"D:\Dev\Git", r"D:\Dev\Git\", "D:/Dev/Git"] {
            let fake = Fake::windows().string(hive, key, "InstallPath", install_path).file(custom);
            let detection = windows(&fake);
            assert_eq!(ids(&detection), ["host:git-bash"], "{key} {install_path}");
            assert_eq!(program(&detection, "host:git-bash"), custom, "{key} {install_path}");
        }
    }
}

#[test]
fn git_bash_is_found_at_the_default_paths_without_a_registry_entry() {
    for path in [
        GIT_BASH,
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        r"C:\Users\u\AppData\Local\Programs\Git\bin\bash.exe",
        r"C:\Users\u\scoop\apps\git\current\bin\bash.exe",
    ] {
        let detection = windows(&Fake::windows().file(path));
        assert_eq!(ids(&detection), ["host:git-bash"], "{path}");
        assert_eq!(program(&detection, "host:git-bash"), path);
        assert_eq!(profile(&detection, "host:git-bash").source, ProfileSource::GitBash);
    }
}

#[test]
fn git_bash_is_found_through_path_for_portable_installations() {
    // What the installer's "Git from the command line" option puts on PATH.
    let fake = Fake::windows()
        .env("PATH", r"C:\Windows\System32;E:\PortableGit\cmd")
        .files(&[r"E:\PortableGit\cmd\git.exe", r"E:\PortableGit\bin\bash.exe"]);
    assert_eq!(program(&windows(&fake), "host:git-bash"), r"E:\PortableGit\bin\bash.exe");

    // Or its Unix tools directory, recognised by the Git for Windows launcher next to it.
    let fake = Fake::windows().env("PATH", r"E:\PortableGit\usr\bin").files(&[
        r"E:\PortableGit\usr\bin\bash.exe",
        r"E:\PortableGit\git-bash.exe",
        r"E:\PortableGit\bin\bash.exe",
    ]);
    assert_eq!(program(&windows(&fake), "host:git-bash"), r"E:\PortableGit\bin\bash.exe");

    // A `bash.exe` on PATH that belongs to nothing known (Cygwin, a stray copy) is not a
    // profile.
    let fake = Fake::windows()
        .env("PATH", r"C:\cygwin64\bin;D:\Stray")
        .files(&[r"C:\cygwin64\bin\bash.exe", r"D:\Stray\bash.exe"]);
    assert!(windows(&fake).profiles.is_empty());
}

#[test]
fn git_bash_prefers_the_registry_and_survives_bad_registry_data() {
    // The registered installation wins over the default location.
    let fake = Fake::windows()
        .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"D:\Dev\Git")
        .files(&[r"D:\Dev\Git\bin\bash.exe", GIT_BASH]);
    assert_eq!(program(&windows(&fake), "host:git-bash"), r"D:\Dev\Git\bin\bash.exe");

    // A stale registration (uninstalled by deleting the folder) falls through silently.
    let fake = Fake::windows()
        .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"D:\Gone\Git")
        .files(&[WINPS, GIT_BASH]);
    let detection = windows(&fake);
    assert_eq!(program(&detection, "host:git-bash"), GIT_BASH);
    no_warnings(&detection);

    // Malformed values are reported and ignored.
    let fake = Fake::windows()
        .value(RegHive::LocalMachine, GIT_KEY, "InstallPath", RegValue::Dword(7))
        .files(&[WINPS, GIT_BASH]);
    let detection = windows(&fake);
    assert_eq!(program(&detection, "host:git-bash"), GIT_BASH);
    one_warning_about(&detection, "InstallPath is not a string");

    for bad in ["", "Git", r"\\server\share\Git", r"C:\Program Files\Git\..\..\Windows"] {
        let fake = Fake::windows()
            .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", bad)
            .files(&[WINPS, GIT_BASH]);
        let detection = windows(&fake);
        assert_eq!(program(&detection, "host:git-bash"), GIT_BASH, "{bad:?}");
        one_warning_about(&detection, "not a local path");
    }

    // Without the terminal launcher, the real Bash under usr\bin is used.
    let fake = Fake::windows().file(r"C:\Program Files\Git\usr\bin\bash.exe");
    assert_eq!(program(&windows(&fake), "host:git-bash"), r"C:\Program Files\Git\usr\bin\bash.exe");
}

#[test]
fn the_wsl_launcher_is_never_a_bash_profile() {
    // This machine's situation: `bash.exe` in System32 and in the Store alias directory, both
    // on PATH, and no real Bash.
    let fake = Fake::windows().files(&[WINPS, CMD, WSL_LAUNCHER, WSL_ALIAS]);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "host:cmd"]);
    assert!(detection.profiles.iter().all(|profile| profile.family != ShellFamily::Bash));

    // Even when something claims that the Windows directory is a Git or MSYS2 root.
    let fake = Fake::windows()
        .env("PATH", r"C:\Windows\System32;C:\Windows\System32\bin;C:\Windows")
        .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"C:\Windows\System32")
        .string(RegHive::CurrentUser, GIT_KEY, "InstallPath", r"C:\Windows")
        .files(&[
            WSL_LAUNCHER,
            WSL_ALIAS,
            r"C:\Windows\System32\cmd\git.exe",
            r"C:\Windows\System32\git-bash.exe",
            r"C:\Windows\System32\msys2_shell.cmd",
            r"C:\Windows\git-bash.exe",
            r"C:\Windows\msys2_shell.cmd",
        ]);
    let detection = windows(&fake);
    assert!(detection.profiles.is_empty(), "{:?}", ids(&detection));

    // And with a real Git Bash installed, the profile is that Bash, not the launcher that
    // comes first on PATH.
    let fake = Fake::windows()
        .env("PATH", r"C:\Windows\System32;C:\Program Files\Git\cmd")
        .files(&[WSL_LAUNCHER, GIT_BASH, r"C:\Program Files\Git\cmd\git.exe"]);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:git-bash"]);
    assert_eq!(program(&detection, "host:git-bash"), GIT_BASH);
}

#[test]
fn msys2_is_found_at_its_default_root_on_the_system_drive_and_through_path() {
    let detection = windows(&Fake::windows().file(MSYS2_BASH));
    assert_eq!(ids(&detection), ["host:msys2"]);
    let found = profile(&detection, "host:msys2");
    assert_eq!(found.family, ShellFamily::Bash);
    assert_eq!(found.source, ProfileSource::Msys2);
    assert_eq!(found.launch.program, MSYS2_BASH);
    // MSYS2 alone is not a default the spec names: it is used, with a warning.
    assert_eq!(detection.default_id.as_deref(), Some("host:msys2"));
    one_warning_about(&detection, "host:msys2");

    let fake = Fake::windows().env("SystemDrive", "D:").file(r"D:\msys64\usr\bin\bash.exe");
    assert_eq!(program(&windows(&fake), "host:msys2"), r"D:\msys64\usr\bin\bash.exe");

    let fake = Fake::windows().file(r"C:\Users\u\scoop\apps\msys2\current\usr\bin\bash.exe");
    assert_eq!(
        program(&windows(&fake), "host:msys2"),
        r"C:\Users\u\scoop\apps\msys2\current\usr\bin\bash.exe"
    );

    let fake = Fake::windows()
        .env("PATH", r"E:\msys2\usr\bin")
        .files(&[r"E:\msys2\usr\bin\bash.exe", r"E:\msys2\msys2_shell.cmd"]);
    assert_eq!(program(&windows(&fake), "host:msys2"), r"E:\msys2\usr\bin\bash.exe");

    // MSYS2's Bash is `usr\bin\bash.exe`; a root without it is not an installation.
    let fake = Fake::windows().file(r"C:\msys64\bin\bash.exe");
    assert!(windows(&fake).profiles.is_empty());
}

#[test]
fn one_executable_found_twice_is_one_profile() {
    // A Git SDK root is both a Git for Windows root and an MSYS2 root, with a single Bash.
    let bash = r"E:\git-sdk\usr\bin\bash.exe";
    let fake = Fake::windows()
        .env("PATH", r"E:\git-sdk\usr\bin;E:/GIT-SDK/usr/bin/;E:\git-sdk\usr\bin")
        .files(&[bash, r"E:\git-sdk\git-bash.exe", r"E:\git-sdk\msys2_shell.cmd"]);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:git-bash"]);
    assert_eq!(program(&detection, "host:git-bash"), bash);
    no_warnings_except_default(&detection);

    // With the terminal launcher present they are two executables, so two profiles.
    let detection = windows(&fake.file(r"E:\git-sdk\bin\bash.exe"));
    assert_eq!(ids(&detection), ["host:git-bash", "host:msys2"]);
}

#[test]
fn only_local_absolute_paths_are_probed() {
    // A share can block for as long as its server does, and a relative entry depends on the
    // working directory: neither is looked at, even though the fake has every file.
    let fake = Fake {
        all_files: true,
        ..Fake::windows()
            .env(
                "PATH",
                r#"\\server\share\bin;.;bin;..\tools;;"C:\Quoted Dir";\\?\UNC\srv\s;C:rel"#,
            )
            .env("USERPROFILE", r"\\fileserver\home\u")
            .env("LOCALAPPDATA", "AppData")
            .env("ProgramFiles", r"\\server\Program Files")
            .env("ProgramW6432", "")
            .env("ProgramFiles(x86)", "x86")
            .env("SCOOP", r"\\server\scoop")
            .env("ComSpec", r"\\server\cmd.exe")
            .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"\\server\Git")
    };
    let detection = windows(&fake);
    let probed = fake.probed.borrow();
    assert!(!probed.is_empty());
    for path in probed.iter() {
        let local = path.as_bytes().get(1..3) == Some(br":\".as_slice());
        assert!(local, "probed a path that is not local and absolute: {path:?}");
    }
    assert_eq!(program(&detection, "host:pwsh"), r"C:\Quoted Dir\pwsh.exe");
}

#[test]
fn nothing_on_a_drive_that_is_not_local_is_ever_touched() {
    // A mapped network drive (`Z:`) looks like any drive path, but a query on it blocks for as
    // long as its server does. `Y:` stands for a removable or optical drive, `X:` for a letter
    // without a volume. Everything points at them, and every file "exists" there.
    let fake = Fake {
        all_files: true,
        ..Fake::windows()
            .remote_drive('Z')
            .remote_drive('Y')
            .remote_drive('X')
            .env("PATH", r"Z:\bin;z:\Git\cmd;Y:\tools;\\?\Z:\usr\bin;X:\msys64\usr\bin")
            .env("SystemRoot", r"Z:\Windows")
            .env("windir", r"Y:\Windows")
            .env("SystemDrive", "Z:")
            .env("ComSpec", r"Z:\Windows\System32\cmd.exe")
            .env("ProgramFiles", r"Z:\Program Files")
            .env("ProgramW6432", r"Y:\Program Files")
            .env("ProgramFiles(x86)", r"X:\Program Files (x86)")
            .env("LOCALAPPDATA", r"Z:\Users\u\AppData\Local")
            .env("USERPROFILE", r"Z:\Users\u")
            .env("SCOOP", r"Y:\scoop")
            .dir(r"Z:\Program Files\PowerShell", &["7"])
            .string(RegHive::LocalMachine, GIT_KEY, "InstallPath", r"Z:\Git")
            .string(RegHive::CurrentUser, GIT_KEY, "InstallPath", r"\\?\Y:\Git")
    };
    let detection = windows(&fake);

    let probed = fake.probed.borrow();
    for path in probed.iter() {
        assert!(!fake.on_remote_drive(path), "touched a path on a drive that is not local: {path}");
    }
    // Only the built-in fallbacks on `C:` were looked at, and they are what is found.
    assert!(!probed.is_empty());
    assert_eq!(ids(&detection), ["host:powershell", "host:cmd", "host:msys2"]);
    assert_eq!(program(&detection, "host:powershell"), WINPS);
    assert_eq!(program(&detection, "host:cmd"), CMD);
    assert_eq!(program(&detection, "host:msys2"), MSYS2_BASH);
    // The registered Git installations are reported, since the user may wonder where Git went.
    let about_git: Vec<&String> =
        detection.warnings.iter().filter(|w| w.contains("not on a local drive")).collect();
    assert_eq!(about_git.len(), 2, "{:?}", detection.warnings);

    // Each drive is asked about once, however many paths name it.
    let mut asked = fake.drives_asked.borrow().clone();
    let total = asked.len();
    asked.sort_unstable();
    asked.dedup();
    assert_eq!(asked.len(), total, "a drive was asked about twice: {:?}", fake.drives_asked);
    assert!(asked.contains(&'Z') && asked.contains(&'C'));

    // The same machine with those drives local finds everything there instead.
    let local = Fake { remote_drives: BTreeSet::new(), ..fake.clone() };
    let detection = windows(&local);
    assert_eq!(program(&detection, "host:pwsh"), r"Z:\bin\pwsh.exe");
    assert_eq!(
        program(&detection, "host:powershell"),
        r"Z:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
    );
    assert_eq!(program(&detection, "host:git-bash"), r"Z:\Git\bin\bash.exe");
}

// --- Windows: WSL distributions from the registry (spec §6.8 "Discovery") ----------------

#[test]
fn wsl2_distributions_become_profiles_with_the_default_first() {
    let fake = Fake::windows()
        .distros(&[(GUID_A, "Ubuntu", 2), (GUID_B, "Debian", 2), (GUID_C, "Alpine", 2)])
        .default_distro(GUID_A);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["wsl:Ubuntu", "wsl:Alpine", "wsl:Debian"]);
    no_warnings_except_default(&detection);

    for (id, distro) in
        [("wsl:Ubuntu", "Ubuntu"), ("wsl:Alpine", "Alpine"), ("wsl:Debian", "Debian")]
    {
        let found = profile(&detection, id);
        assert_eq!(found.name, format!("{distro} (WSL)"));
        assert_eq!(found.source, ProfileSource::Wsl);
        // Spec §6.8: the shell is read inside the distribution, not assumed.
        assert_eq!(found.family, ShellFamily::Other);
        assert_eq!(found.launch.env, ExecEnv::Wsl { distro: distro.to_owned() });
        assert_eq!(found.launch.program, "");
        assert!(found.launch.args.is_empty());
        assert_eq!(found.launch.cwd, None);
        assert!(found.launch.env_overrides.is_empty());
        assert_eq!(found.version, None);
        assert!(!found.hidden);
    }
    assert_eq!(profile(&detection, "wsl:Ubuntu").note.as_deref(), Some("Default WSL distribution"));
    assert_eq!(profile(&detection, "wsl:Debian").note, None);

    // The default is matched without case, and another default reorders the list.
    let detection = windows(&fake.clone().default_distro(&GUID_B.to_uppercase()));
    assert_eq!(ids(&detection), ["wsl:Debian", "wsl:Alpine", "wsl:Ubuntu"]);

    // No default recorded: by name, no remark.
    let mut no_default = fake;
    no_default.values.remove(&(
        RegHive::CurrentUser,
        LXSS.to_lowercase(),
        "defaultdistribution".to_owned(),
    ));
    let detection = windows(&no_default);
    assert_eq!(ids(&detection), ["wsl:Alpine", "wsl:Debian", "wsl:Ubuntu"]);
    assert!(detection.profiles.iter().all(|profile| profile.note.is_none()));
}

/// WSL distributions alone give no default the spec names; that one warning is expected.
fn no_warnings_except_default(detection: &Detection) {
    let others: Vec<&String> =
        detection.warnings.iter().filter(|w| !w.contains("usual default shell")).collect();
    assert!(others.is_empty(), "unexpected warnings: {others:?}");
}

#[test]
fn a_wsl_distribution_is_never_the_default_while_a_host_shell_exists() {
    let detection = windows(&windows_with_everything());
    assert_eq!(detection.default_id.as_deref(), Some("host:pwsh"));
    let fake = Fake::windows().file(WINPS).distros(&[(GUID_A, "Ubuntu", 2)]).default_distro(GUID_A);
    let detection = windows(&fake);
    assert_eq!(detection.default_id.as_deref(), Some("host:powershell"));
    no_warnings(&detection);
}

#[test]
fn wsl1_distributions_are_listed_hidden_with_a_note() {
    let fake = Fake::windows()
        .file(WINPS)
        .distros(&[(GUID_A, "Legacy", 0), (GUID_B, "OldUbuntu", 1), (GUID_C, "Ubuntu", 2)])
        .default_distro(GUID_B);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "wsl:OldUbuntu", "wsl:Legacy", "wsl:Ubuntu"]);
    for id in ["wsl:OldUbuntu", "wsl:Legacy"] {
        let found = profile(&detection, id);
        assert!(found.hidden, "{id}");
        assert_eq!(found.note.as_deref(), Some("WSL1 is not supported"), "{id}");
        assert_eq!(found.source, ProfileSource::Wsl);
    }
    assert!(!profile(&detection, "wsl:Ubuntu").hidden);
    // WSL1 is a supported state of a machine, not a problem to report.
    no_warnings(&detection);
}

#[test]
fn utility_distributions_are_hidden() {
    let fake = Fake::windows().distros(&[
        (GUID_A, "docker-desktop", 2),
        (GUID_B, "docker-desktop-data", 2),
        (GUID_C, "Rancher-Desktop", 2),
    ]);
    let detection = windows(&fake.clone().default_distro(GUID_A));
    assert_eq!(
        ids(&detection),
        ["wsl:docker-desktop", "wsl:docker-desktop-data", "wsl:Rancher-Desktop"]
    );
    for found in &detection.profiles {
        assert!(found.hidden, "{}", found.id);
        assert_eq!(found.note.as_deref(), Some("Utility distribution"), "{}", found.id);
    }
    // Hidden profiles are never the default, even when nothing else exists.
    assert_eq!(detection.default_id, None);
    no_warnings(&detection);

    // A name that merely resembles one is a normal distribution.
    let detection = windows(&Fake::windows().distros(&[(GUID_A, "my-docker-desktop", 2)]));
    assert!(!profile(&detection, "wsl:my-docker-desktop").hidden);
}

#[test]
fn this_machines_registry_gives_ubuntu_and_a_hidden_docker_desktop() {
    // The values the lead recorded on the development machine (brief, "Research facts").
    let fake = Fake::windows()
        .files(&[WINPS, CMD])
        .distros(&[
            ("{1165c548-f820-4a1d-b55b-b954ad1ea8a0}", "Ubuntu", 2),
            ("{3eeec11a-864b-434c-8533-187fcc18044e}", "docker-desktop", 2),
        ])
        .default_distro("{1165c548-f820-4a1d-b55b-b954ad1ea8a0}");
    let detection = windows(&fake);
    assert_eq!(
        ids(&detection),
        ["host:powershell", "host:cmd", "wsl:Ubuntu", "wsl:docker-desktop"]
    );
    assert!(!profile(&detection, "wsl:Ubuntu").hidden);
    assert!(profile(&detection, "wsl:docker-desktop").hidden);
    no_warnings(&detection);
}

#[test]
fn no_lxss_key_means_no_wsl_profiles_and_no_warning() {
    let detection = windows(&Fake::windows().files(&[WINPS, CMD]));
    assert_eq!(ids(&detection), ["host:powershell", "host:cmd"]);
    no_warnings(&detection);

    // WSL installed, nothing registered yet.
    let fake = Fake::windows().files(&[WINPS, CMD]).subkeys(RegHive::CurrentUser, LXSS, &[]);
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "host:cmd"]);
    no_warnings(&detection);
}

#[test]
fn malformed_wsl_registrations_warn_and_never_panic() {
    let key = |guid: &str| format!("{LXSS}\\{guid}");
    let base = || Fake::windows().file(WINPS).distros(&[(GUID_A, "Ubuntu", 2)]);
    let with_extra_key = || base().subkeys(RegHive::CurrentUser, LXSS, &[GUID_A, GUID_B]);

    // No name, a name of the wrong type, an unusable name: skipped with a warning.
    let detection = windows(&with_extra_key());
    assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"]);
    one_warning_about(&detection, "no DistributionName");

    let fake = with_extra_key().value(
        RegHive::CurrentUser,
        &key(GUID_B),
        "DistributionName",
        RegValue::Dword(1),
    );
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"]);
    one_warning_about(&detection, "DistributionName is not a string");

    // Only short names of `A-Z a-z 0-9 . _ -` that do not start with `-` or `.` are taken:
    // the name is shown in a list, used in ids, and later passed on a command line.
    let long = "x".repeat(65);
    let bad_names = [
        "",
        " ",
        "Ubu\nntu",
        " padded ",
        "Ubuntu LTS",
        "-d",
        "--exec",
        ".hidden",
        "Evil\u{202e}utnubU",
        "Ubuntu\u{200b}",
        "Ubunt\u{0443}",
        "a/b",
        "$(reboot)",
        long.as_str(),
    ];
    for bad in bad_names {
        let fake =
            with_extra_key().string(RegHive::CurrentUser, &key(GUID_B), "DistributionName", bad);
        let detection = windows(&fake);
        assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"], "{bad:?}");
        one_warning_about(&detection, "unusable DistributionName");
        // The rejected name is not repeated in the warning.
        if !bad.trim().is_empty() {
            assert!(!detection.warnings[0].contains(bad), "{:?}", detection.warnings);
        }
    }
    // The longest name that is taken.
    let longest = "x".repeat(64);
    let fake =
        with_extra_key().string(RegHive::CurrentUser, &key(GUID_B), "DistributionName", &longest);
    let detection = windows(&fake);
    assert_eq!(
        profile(&detection, &format!("wsl:{longest}")).launch.env,
        ExecEnv::Wsl { distro: longest.clone() }
    );
    no_warnings(&detection);

    // A subkey name is registry text as well: it reaches a warning only as plain characters.
    let odd_key = "{bad\u{202e}\nkey}";
    let fake = base().subkeys(RegHive::CurrentUser, LXSS, &[GUID_A, odd_key]);
    let detection = windows(&fake);
    one_warning_about(&detection, "Lxss\\{bad??key}: no DistributionName");

    // The same name registered twice (WSL compares names without case): one profile.
    let fake =
        with_extra_key().string(RegHive::CurrentUser, &key(GUID_B), "DistributionName", "UBUNTU");
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"]);
    one_warning_about(&detection, "registered twice");

    // A version that is not 0, 1, or 2, or not a number: listed hidden, with a warning.
    for bad in [RegValue::Dword(3), RegValue::String("2".to_owned()), RegValue::Other] {
        let fake = base().value(RegHive::CurrentUser, &key(GUID_A), "Version", bad.clone());
        let detection = windows(&fake);
        let found = profile(&detection, "wsl:Ubuntu");
        assert!(found.hidden, "{bad:?}");
        assert_eq!(found.note.as_deref(), Some("Unknown WSL version"), "{bad:?}");
        assert_eq!(detection.warnings.len(), 1, "{bad:?}: {:?}", detection.warnings);
    }

    // A state other than "installed" (1): hidden. Transient states are normal, so only an
    // unreadable one warns.
    let fake = base().value(RegHive::CurrentUser, &key(GUID_A), "State", RegValue::Dword(3));
    let detection = windows(&fake);
    assert!(profile(&detection, "wsl:Ubuntu").hidden);
    assert_eq!(profile(&detection, "wsl:Ubuntu").note.as_deref(), Some("Not installed (state 3)"));
    no_warnings(&detection);

    let fake = base().value(RegHive::CurrentUser, &key(GUID_A), "State", RegValue::Other);
    let detection = windows(&fake);
    assert!(profile(&detection, "wsl:Ubuntu").hidden);
    one_warning_about(&detection, "State");

    let mut no_state = base();
    no_state.values.remove(&(RegHive::CurrentUser, key(GUID_A).to_lowercase(), "state".to_owned()));
    let detection = windows(&no_state);
    assert!(profile(&detection, "wsl:Ubuntu").hidden);
    assert_eq!(profile(&detection, "wsl:Ubuntu").note.as_deref(), Some("Not installed (no state)"));

    // The WSL service reads a missing Version as the current version, 2.
    let mut no_version = base();
    no_version.values.remove(&(
        RegHive::CurrentUser,
        key(GUID_A).to_lowercase(),
        "version".to_owned(),
    ));
    let detection = windows(&no_version);
    assert!(!profile(&detection, "wsl:Ubuntu").hidden);
    no_warnings(&detection);

    // A default that is not a string, or that names no usable registration.
    let fake = base().value(RegHive::CurrentUser, LXSS, "DefaultDistribution", RegValue::Dword(0));
    let detection = windows(&fake);
    assert_eq!(profile(&detection, "wsl:Ubuntu").note, None);
    one_warning_about(&detection, "DefaultDistribution is not a string");

    let detection = windows(&base().default_distro(GUID_C));
    assert_eq!(profile(&detection, "wsl:Ubuntu").note, None);
    one_warning_about(&detection, "DefaultDistribution");

    let detection = windows(&base().default_distro("  "));
    no_warnings(&detection);

    // Subkey names are whatever the registry holds.
    let weird = ["", "not-a-guid", "{a}\\b", "\u{0}", GUID_A, GUID_A];
    let detection = windows(&base().subkeys(RegHive::CurrentUser, LXSS, &weird));
    assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"]);
    assert_eq!(detection.warnings.len(), 4, "{:?}", detection.warnings);
}

// --- Windows: WSL distributions from `wsl.exe --list --verbose` (spec §6.10 "Discovery") ----

/// `text` as `wsl.exe` writes it to a pipe: UTF-16LE.
fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Recorded on Windows Server 2025 with WSL 2.4: one distribution running, one stopped, one
/// WSL1 distribution, a utility distribution.
const LISTED: &str = "  NAME              STATE           VERSION\r\n\
                      * Ubuntu            Running         2\r\n  \
                      Alpine            Stopped         2\r\n  \
                      OldOne            Stopped         1\r\n  \
                      docker-desktop    Stopped         2\r\n";

#[test]
fn the_listing_of_wsl_exe_decides_which_distributions_are_profiles() {
    // The registry still names Debian, which `wsl.exe` no longer lists: the listing wins.
    let fake = Fake::windows()
        .files(&[WINPS])
        .distros(&[(GUID_A, "Ubuntu", 2), (GUID_B, "Debian", 2)])
        .default_distro(GUID_B)
        .listing(WslListing::Output(utf16(LISTED)));
    let detection = windows(&fake);
    assert_eq!(
        ids(&detection),
        ["host:powershell", "wsl:Ubuntu", "wsl:Alpine", "wsl:docker-desktop", "wsl:OldOne"]
    );
    no_warnings(&detection);
    assert_eq!(*fake.wsl_runs.borrow(), 1);
    let ubuntu = profile(&detection, "wsl:Ubuntu");
    assert_eq!(ubuntu.name, "Ubuntu (WSL)");
    assert_eq!(ubuntu.launch.env, ExecEnv::Wsl { distro: "Ubuntu".into() });
    assert_eq!(ubuntu.note.as_deref(), Some("Default WSL distribution"));
    assert!(!ubuntu.hidden && !profile(&detection, "wsl:Alpine").hidden);
    assert!(profile(&detection, "wsl:OldOne").hidden, "WSL1 is not supported (spec §2.3)");
    assert!(profile(&detection, "wsl:docker-desktop").hidden);

    // UTF-8 (`WSL_UTF8=1`) reads the same.
    let detection = windows(&fake.clone().listing(WslListing::Output(LISTED.as_bytes().into())));
    assert_eq!(profile(&detection, "wsl:Ubuntu").note.as_deref(), Some("Default WSL distribution"));
}

#[test]
fn a_stopped_vm_lists_its_distributions_as_stopped_profiles() {
    let stopped = "  NAME      STATE           VERSION\r\n* Ubuntu    Stopped         2\r\n";
    let fake = Fake::windows()
        .files(&[WINPS])
        .distros(&[(GUID_A, "Ubuntu", 2)])
        .listing(WslListing::Output(utf16(stopped)));
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu"]);
    assert!(!profile(&detection, "wsl:Ubuntu").hidden);
    no_warnings(&detection);
}

#[test]
fn a_failed_slow_or_empty_listing_falls_back_to_the_registry_with_a_warning() {
    let base = || {
        Fake::windows()
            .files(&[WINPS])
            .distros(&[(GUID_A, "Ubuntu", 2), (GUID_B, "Debian", 2)])
            .default_distro(GUID_A)
    };
    let empty = "Windows Subsystem for Linux has no installed distributions.\r\n";
    for (listing, why) in [
        (WslListing::TimedOut, "did not answer in time"),
        (WslListing::Failed("exit status Some(-1)".into()), "failed"),
        (WslListing::Output(utf16(empty)), "printed no distribution"),
        (WslListing::Output(Vec::new()), "printed no distribution"),
    ] {
        let detection = windows(&base().listing(listing));
        assert_eq!(ids(&detection), ["host:powershell", "wsl:Ubuntu", "wsl:Debian"], "{why}");
        one_warning_about(&detection, why);
    }
}

#[test]
fn wsl_exe_is_not_run_without_registrations() {
    let listing = WslListing::Output(utf16(LISTED));
    let none = Fake::windows().files(&[WINPS]).listing(listing.clone());
    assert_eq!(ids(&windows(&none)), ["host:powershell"]);
    let empty =
        Fake::windows().files(&[WINPS]).subkeys(RegHive::CurrentUser, LXSS, &[]).listing(listing);
    assert_eq!(ids(&windows(&empty)), ["host:powershell"]);
    assert_eq!(*none.wsl_runs.borrow() + *empty.wsl_runs.borrow(), 0);
}

#[test]
fn listed_names_are_checked_as_registry_names_are() {
    let listing = "  NAME   STATE   VERSION\r\n* -d   Running   2\r\n  ok   Stopped   2\r\n  \
                   OK   Stopped   2\r\n  a;b   Stopped   2\r\n";
    let fake = Fake::windows()
        .files(&[WINPS])
        .distros(&[(GUID_A, "ok", 2)])
        .listing(WslListing::Output(utf16(listing)));
    let detection = windows(&fake);
    assert_eq!(ids(&detection), ["host:powershell", "wsl:ok"], "an option and punctuation");
    assert_eq!(detection.warnings.len(), 2, "{:?}", detection.warnings);
}

#[test]
fn a_huge_lxss_key_is_read_up_to_a_bound() {
    let guids: Vec<String> = (0..400).map(|n| format!("{{{n:08}}}")).collect();
    let names: Vec<String> = (0..400).map(|n| format!("distro-{n:03}")).collect();
    let registrations: Vec<(&str, &str, u32)> =
        guids.iter().zip(&names).map(|(guid, name)| (guid.as_str(), name.as_str(), 2)).collect();
    let detection = windows(&Fake::windows().distros(&registrations));
    assert_eq!(detection.profiles.len(), 256);
    assert!(detection.warnings.iter().any(|w| w.contains("only the first 256")));
}

// --- Linux and macOS (spec §10.5) ---------------------------------------------------------

/// A Unix machine with every shell spec §10.5 names, zsh being the login shell.
fn unix_with_everything() -> Fake {
    Fake::unix()
        .files(&["/bin/zsh", "/usr/bin/bash", "/usr/bin/zsh", "/usr/bin/fish", "/usr/bin/pwsh"])
        .passwd("/bin/zsh")
        .env("SHELL", "/bin/zsh")
        .etc_shells("# /etc/shells: valid login shells\n/bin/sh\n/bin/zsh\n/usr/bin/bash\n")
}

#[test]
fn unix_with_every_shell_lists_the_login_shell_first_and_makes_it_the_default() {
    for (os, login_args) in [(HostOs::Linux, &[][..]), (HostOs::MacOs, &["-l"][..])] {
        let detection = detect_with(&unix_with_everything(), os);
        assert_eq!(ids(&detection), ["host:zsh", "host:bash", "host:fish", "host:pwsh"], "{os:?}");
        assert_eq!(detection.default_id.as_deref(), Some("host:zsh"), "{os:?}");
        no_warnings(&detection);

        let expected = [
            ("host:zsh", "Zsh", ShellFamily::Zsh, "/bin/zsh"),
            ("host:bash", "Bash", ShellFamily::Bash, "/usr/bin/bash"),
            ("host:fish", "fish", ShellFamily::Fish, "/usr/bin/fish"),
            ("host:pwsh", "PowerShell", ShellFamily::Pwsh, "/usr/bin/pwsh"),
        ];
        for (id, name, family, program) in expected {
            let found = profile(&detection, id);
            assert_eq!(found.name, name);
            assert_eq!(found.family, family, "{id}");
            assert_eq!(found.source, ProfileSource::HostShell, "{id}");
            assert_eq!(found.launch.env, ExecEnv::Host, "{id}");
            assert_eq!(found.launch.program, program, "{id}");
            // macOS terminals start login shells; Linux terminals do not.
            assert_eq!(found.launch.args, login_args, "{os:?} {id}");
            assert_eq!(found.launch.cwd, None, "{id}");
            assert!(found.launch.env_overrides.is_empty(), "{id}");
            assert_eq!(found.version, None, "{id}");
            assert!(!found.hidden, "{id}");
            assert_eq!(found.note, None, "{id}");
        }
    }
}

#[test]
fn unix_with_no_shell_finds_nothing_and_says_why() {
    for os in [HostOs::Linux, HostOs::MacOs] {
        let detection = detect_with(&Fake::unix(), os);
        assert!(detection.profiles.is_empty());
        assert_eq!(detection.default_id, None);
        one_warning_about(&detection, "no login shell in the passwd database");

        let detection = detect_with(&Fake::default(), os);
        assert!(detection.profiles.is_empty());
        assert_eq!(detection.default_id, None);
    }
}

#[test]
fn the_passwd_login_shell_wins_over_the_shell_variable() {
    // `$SHELL` is inherited and may be stale or set by a parent program: it is only a hint.
    let fake = Fake::unix()
        .files(&["/bin/zsh", "/usr/bin/fish"])
        .passwd("/bin/zsh")
        .env("SHELL", "/usr/bin/fish");
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(detection.default_id.as_deref(), Some("host:zsh"));
    // fish is still offered, as an installed shell.
    assert_eq!(ids(&detection), ["host:zsh", "host:fish"]);
    no_warnings(&detection);

    // The login shell need not be on PATH or in a usual directory.
    let fake =
        Fake::unix().file("/opt/tools/bin/zsh").passwd("/opt/tools/bin/zsh").without_env("SHELL");
    let detection = detect_with(&fake, HostOs::MacOs);
    assert_eq!(ids(&detection), ["host:zsh"]);
    assert_eq!(program(&detection, "host:zsh"), "/opt/tools/bin/zsh");
    no_warnings(&detection);
}

#[test]
fn an_unusable_passwd_shell_falls_back_to_the_shell_variable_then_bin_sh() {
    let installed = || Fake::unix().files(&["/usr/bin/fish", "/bin/sh", "/usr/bin/bash"]);
    let cases = [
        ("missing on disk", Some("/bin/zsh"), "is not an executable file"),
        ("not a path", Some("zsh"), "is not an absolute path"),
        ("empty", Some(""), "is not an absolute path"),
        ("logins disabled", Some("/usr/sbin/nologin"), "does not allow logins"),
        ("logins disabled", Some("/bin/false"), "does not allow logins"),
        ("no passwd entry", None, "no login shell in the passwd database"),
    ];
    for (case, passwd, reason) in cases {
        let mut fake =
            installed().files(&["/usr/sbin/nologin", "/bin/false"]).env("SHELL", "/usr/bin/fish");
        fake.passwd = passwd.map(str::to_owned);
        let detection = detect_with(&fake, HostOs::Linux);
        assert_eq!(detection.default_id.as_deref(), Some("host:fish"), "{case}");
        assert_eq!(ids(&detection), ["host:fish", "host:bash"], "{case}");
        assert_eq!(detection.warnings.len(), 2, "{case}: {:?}", detection.warnings);
        assert!(detection.warnings[0].contains(reason), "{case}: {:?}", detection.warnings);
        assert!(detection.warnings[1].contains("$SHELL"), "{case}: {:?}", detection.warnings);
    }

    // `$SHELL` unusable as well: /bin/sh, as a profile of its own.
    for shell in [None, Some("/bin/zsh"), Some("fish"), Some("/usr/sbin/nologin")] {
        let mut fake = installed().passwd("/bin/zsh");
        if let Some(shell) = shell {
            fake = fake.env("SHELL", shell);
        }
        let detection = detect_with(&fake, HostOs::Linux);
        assert_eq!(detection.default_id.as_deref(), Some("host:sh"), "{shell:?}");
        assert_eq!(ids(&detection), ["host:sh", "host:bash", "host:fish"], "{shell:?}");
        let sh = profile(&detection, "host:sh");
        assert_eq!((sh.name.as_str(), sh.family), ("sh", ShellFamily::Other));
        assert!(
            detection.warnings.iter().any(|w| w.contains("/bin/sh")),
            "{:?}",
            detection.warnings
        );
    }

    // Nothing usable as a login shell: the first installed shell, with a warning.
    let fake = Fake::unix().file("/usr/bin/bash").passwd("/bin/zsh");
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(detection.default_id.as_deref(), Some("host:bash"));
    assert!(detection.warnings.iter().any(|w| w.contains("usual default shell")));
}

#[test]
fn shells_in_etc_shells_that_are_missing_on_disk_are_skipped() {
    let etc_shells = "\
# /etc/shells: valid login shells
/bin/sh
/bin/bash   # the usual one
/usr/bin/zsh
/opt/fish/bin/fish
relative/pwsh

#/usr/bin/pwsh
/opt/ps/pwsh
";
    // Listed, but only bash and the fish in an unusual directory exist.
    let fake = Fake::unix()
        .files(&["/bin/bash", "/opt/fish/bin/fish"])
        .passwd("/bin/bash")
        .etc_shells(etc_shells);
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(ids(&detection), ["host:bash", "host:fish"]);
    // /etc/shells is how a shell outside PATH and the usual directories is found.
    assert_eq!(program(&detection, "host:fish"), "/opt/fish/bin/fish");
    no_warnings(&detection);
    // Comments are not entries, and are not part of one.
    assert!(!fake.probed.borrow().iter().any(|path| path.contains('#') || path.contains("  ")));

    // PATH is asked first: it is what typing the name starts.
    let fake = Fake::unix()
        .files(&["/bin/bash", "/opt/fish/bin/fish", "/usr/local/bin/fish"])
        .passwd("/bin/bash")
        .etc_shells(etc_shells);
    assert_eq!(program(&detect_with(&fake, HostOs::Linux), "host:fish"), "/usr/local/bin/fish");
}

#[test]
fn pwsh_is_detected_on_linux_and_macos() {
    // Spec §11.1 rule 5: shells are not tied to platforms.
    let cases = [
        (
            "on PATH",
            Fake::unix().env("PATH", "/home/u/.dotnet/tools:/usr/bin"),
            "/home/u/.dotnet/tools/pwsh",
        ),
        (
            "in a usual directory, minimal PATH",
            Fake::unix().env("PATH", "/usr/bin:/bin"),
            "/usr/local/bin/pwsh",
        ),
        ("Homebrew on Apple silicon", Fake::unix().without_env("PATH"), "/opt/homebrew/bin/pwsh"),
        ("snap", Fake::unix(), "/snap/bin/pwsh"),
        ("Microsoft's Linux package", Fake::unix(), "/opt/microsoft/powershell/7/pwsh"),
        ("Microsoft's macOS package", Fake::unix(), "/usr/local/microsoft/powershell/7/pwsh"),
        ("listed in /etc/shells", Fake::unix().etc_shells("/opt/ps/pwsh\n"), "/opt/ps/pwsh"),
    ];
    for os in [HostOs::Linux, HostOs::MacOs] {
        for (case, fake, path) in &cases {
            let fake = fake.clone().files(&["/bin/bash", path]).passwd("/bin/bash");
            let detection = detect_with(&fake, os);
            assert_eq!(ids(&detection), ["host:bash", "host:pwsh"], "{case}");
            let pwsh = profile(&detection, "host:pwsh");
            assert_eq!(pwsh.launch.program, *path, "{case}");
            assert_eq!(pwsh.family, ShellFamily::Pwsh, "{case}");
            assert_eq!(pwsh.name, "PowerShell", "{case}");
        }
    }

    // And it can be the login shell, hence the default.
    let fake = Fake::unix().files(&["/usr/bin/pwsh", "/bin/bash"]).passwd("/usr/bin/pwsh");
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(ids(&detection), ["host:pwsh", "host:bash"]);
    assert_eq!(detection.default_id.as_deref(), Some("host:pwsh"));
    no_warnings(&detection);
}

#[test]
fn a_login_shell_of_another_kind_gets_a_profile_named_after_it() {
    for os in [HostOs::Linux, HostOs::MacOs] {
        let fake = Fake::unix().files(&["/usr/bin/nu", "/bin/bash"]).passwd("/usr/bin/nu");
        let detection = detect_with(&fake, os);
        assert_eq!(ids(&detection), ["host:nu", "host:bash"]);
        assert_eq!(detection.default_id.as_deref(), Some("host:nu"));
        let nu = profile(&detection, "host:nu");
        assert_eq!(nu.name, "nu");
        assert_eq!(nu.family, ShellFamily::Other);
        assert_eq!(nu.launch.program, "/usr/bin/nu");
        // Only shells known to accept `-l` get it.
        assert!(nu.launch.args.is_empty(), "{os:?}");
        no_warnings(&detection);
    }

    let fake = Fake::unix().file("/opt/My Shell/Ksh 93").passwd("/opt/My Shell/Ksh 93");
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(ids(&detection), ["host:ksh-93"]);
    assert_eq!(profile(&detection, "host:ksh-93").name, "Ksh 93");
}

#[test]
fn each_unix_shell_kind_is_listed_once() {
    // A merged-/usr system lists bash under both /bin and /usr/bin, and a user may have a
    // newer bash as the login shell: one Bash profile, the login shell.
    let fake = Fake::unix()
        .files(&["/usr/local/bin/bash", "/usr/bin/bash", "/bin/bash", "/bin/zsh", "/usr/bin/zsh"])
        .passwd("/usr/local/bin/bash")
        .etc_shells("/bin/bash\n/usr/bin/bash\n/usr/local/bin/bash\n/bin/zsh\n/usr/bin/zsh\n")
        .env("PATH", "/usr/bin:/usr/bin/:/bin:/usr/bin");
    let detection = detect_with(&fake, HostOs::Linux);
    assert_eq!(ids(&detection), ["host:bash", "host:zsh"]);
    assert_eq!(program(&detection, "host:bash"), "/usr/local/bin/bash");
    assert_eq!(program(&detection, "host:zsh"), "/usr/bin/zsh");
    no_warnings(&detection);
}

#[test]
fn unix_rules_never_read_the_registry_or_report_windows_profiles() {
    let fake =
        Fake { windows: false, passwd: Some("/bin/bash".to_owned()), ..windows_with_everything() }
            .env("PATH", "/usr/bin:/bin")
            .file("/bin/bash");
    for os in [HostOs::Linux, HostOs::MacOs] {
        let detection = detect_with(&fake, os);
        assert_eq!(ids(&detection), ["host:bash"]);
        assert!(detection.profiles.iter().all(|p| p.source == ProfileSource::HostShell));
    }
    // And the Windows rules ignore the passwd database and /etc/shells.
    let fake = Fake::windows().passwd("/bin/bash").etc_shells("/bin/bash\n").file("/bin/bash");
    assert!(windows(&fake).profiles.is_empty());
}

// --- Ids, order, determinism ---------------------------------------------------------------

#[test]
fn ids_are_unique_and_results_are_deterministic() {
    let views = [
        (windows_with_everything(), HostOs::Windows),
        (unix_with_everything(), HostOs::Linux),
        (unix_with_everything(), HostOs::MacOs),
    ];
    for (fake, os) in views {
        let first = detect_with(&fake, os);
        let unique: BTreeSet<&str> = ids(&first).into_iter().collect();
        assert_eq!(unique.len(), first.profiles.len());
        for _ in 0..3 {
            assert_eq!(detect_with(&fake, os), first);
        }
    }

    // The order of registry enumeration and of PATH duplicates does not change the result.
    let forward = Fake::windows().distros(&[
        (GUID_A, "Ubuntu", 2),
        (GUID_B, "Debian", 2),
        (GUID_C, "Arch", 2),
    ]);
    let backward = Fake::windows().distros(&[
        (GUID_C, "Arch", 2),
        (GUID_B, "Debian", 2),
        (GUID_A, "Ubuntu", 2),
    ]);
    assert_eq!(windows(&forward), windows(&backward));
    assert_eq!(ids(&windows(&forward)), ["wsl:Arch", "wsl:Debian", "wsl:Ubuntu"]);
}

#[test]
fn ids_do_not_depend_on_where_a_shell_is_installed() {
    // The id names the kind of shell, so a stored reference to a profile survives the shell
    // being reinstalled elsewhere, and is the same on every machine.
    let a = windows(
        &Fake::windows().dir(r"C:\Program Files\PowerShell", &["7"]).files(&[PWSH_MSI, GIT_BASH]),
    );
    let b = windows(
        &Fake::windows()
            .string(RegHive::CurrentUser, GIT_KEY, "InstallPath", r"D:\Git")
            .files(&[PWSH_DOTNET, r"D:\Git\bin\bash.exe"]),
    );
    assert_eq!(ids(&a), ids(&b));
    assert_eq!(ids(&a), ["host:pwsh", "host:git-bash"]);
}

/// Brief, required test 5, with spec §6.10 "Discovery": detection starts one process,
/// `wsl.exe --list --verbose` from the Windows system directory with a timeout, and no other.
/// The rules and the Unix host contain nothing that could start one; the Windows host starts
/// exactly one program, by its full path in the system directory (never a name looked up on
/// `PATH`), and only through the listing.
#[test]
fn the_detection_sources_start_only_the_wsl_listing() {
    let starts = [
        "std::process",
        "Command::",
        "CreateProcess",
        "ShellExecute",
        "WinExec",
        "posix_spawn",
        "fork(",
        "execv",
        "execl",
        "system(",
        "popen(",
        "\"wsl\"",
    ];
    let rules = [
        ("profiles.rs", include_str!("../src/profiles.rs")),
        ("win_rules.rs", include_str!("../src/profiles/win_rules.rs")),
        ("unix_rules.rs", include_str!("../src/profiles/unix_rules.rs")),
        ("wsl_list.rs", include_str!("../src/profiles/wsl_list.rs")),
        ("host_unix.rs", include_str!("../src/profiles/host_unix.rs")),
    ];
    for (file, text) in rules {
        for token in starts {
            assert!(!text.contains(token), "{file} contains {token:?}");
        }
    }
    let host = include_str!("../src/profiles/host_win.rs");
    for token in ["CreateProcess", "ShellExecute", "WinExec", "\"wsl\"", "Command::new(\""] {
        assert!(!host.contains(token), "host_win.rs contains {token:?}");
    }
    assert_eq!(host.matches("Command::new(").count(), 1, "one program is started");
    assert_eq!(host.matches(".spawn()").count(), 1, "once");
    assert!(host.contains("let program = dir.join(\"wsl.exe\");"));
    assert!(host.contains("let Some(dir) = system_directory() else"));
    assert!(host.contains("run_listing(&program, &[\"--list\", \"--verbose\"], timeout)"));
}

// --- Property: arbitrary views never panic and keep the invariants ------------------------

/// Paths that the rules probe, so that random views actually reach every branch.
const INTERESTING_FILES: &[&str] = &[
    WINPS,
    CMD,
    WSL_LAUNCHER,
    WSL_ALIAS,
    PWSH_MSI,
    PWSH_STORE,
    PWSH_DOTNET,
    GIT_BASH,
    MSYS2_BASH,
    r"C:\Program Files\PowerShell\7-preview\pwsh.exe",
    r"C:\Program Files\Git\usr\bin\bash.exe",
    r"C:\Program Files\Git\cmd\git.exe",
    r"C:\Program Files\Git\git-bash.exe",
    r"C:\msys64\msys2_shell.cmd",
    r"C:\Windows\System32\pwsh.exe",
    r"D:\x\bin\bash.exe",
    r"D:\x\usr\bin\bash.exe",
    r"D:\x\git-bash.exe",
    r"D:\x\msys2_shell.cmd",
    r"D:\x\cmd\git.exe",
    "/bin/sh",
    "/bin/bash",
    "/usr/bin/bash",
    "/bin/zsh",
    "/usr/bin/fish",
    "/usr/bin/pwsh",
    "/usr/local/bin/nu",
    "/usr/sbin/nologin",
    "/bin/false",
];

const INTERESTING_DIRS: &[&str] = &[
    r"C:\Windows",
    r"C:\Windows\System32",
    r"C:\Program Files",
    r"C:\Program Files (x86)",
    r"C:\Program Files\Git",
    r"C:\Program Files\Git\cmd",
    r"C:\Program Files\Git\usr\bin",
    r"C:\Users\u",
    r"C:\Users\u\AppData\Local",
    r"C:\Users\u\AppData\Local\Microsoft\WindowsApps",
    r"C:\msys64",
    "C:",
    r"C:\",
    r"D:\x",
    r"D:\x\bin",
    r"D:\x\usr\bin",
    r"D:\x\cmd",
    r"\\server\share",
    r"\\?\C:\Windows",
    "..",
    "",
    "/",
    "/bin",
    "/usr/bin",
    "/usr/local/bin",
];

const ENV_NAMES: &[&str] = &[
    "PATH",
    "SystemRoot",
    "windir",
    "SystemDrive",
    "ComSpec",
    "ProgramFiles",
    "ProgramW6432",
    "ProgramFiles(x86)",
    "LOCALAPPDATA",
    "USERPROFILE",
    "SCOOP",
    "SHELL",
];

/// Any text at all: every Unicode scalar value, control characters and NUL included.
fn any_text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..12).prop_map(|chars| chars.into_iter().collect())
}

fn interesting(pool: &'static [&'static str]) -> impl Strategy<Value = String> {
    prop::sample::select(pool).prop_map(str::to_owned)
}

/// A path-like string: a known file or directory, text, or a known directory with a suffix.
fn any_path() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => interesting(INTERESTING_FILES),
        3 => interesting(INTERESTING_DIRS),
        1 => any_text(),
        1 => (interesting(INTERESTING_DIRS), any_text()).prop_map(|(dir, tail)| format!("{dir}\\{tail}")),
        1 => (interesting(INTERESTING_DIRS), any_text()).prop_map(|(dir, tail)| format!("{dir}/{tail}")),
    ]
}

fn any_env_value() -> impl Strategy<Value = String> {
    prop_oneof![
        any_path(),
        prop::collection::vec(any_path(), 0..6).prop_map(|parts| parts.join(";")),
        prop::collection::vec(any_path(), 0..6).prop_map(|parts| parts.join(":")),
    ]
}

const REG_STRINGS: &[&str] = &[
    "Ubuntu",
    "ubuntu",
    "docker-desktop",
    "Debian",
    "-d",
    ".hidden",
    "Ubuntu LTS",
    "Ubu\u{202e}ntu",
    GUID_A,
    GUID_B,
];
const GUIDS: &[&str] = &[GUID_A, GUID_B, GUID_C];
const VERSION_DIRS: &[&str] = &["7", "6", "8", "7-preview", "07", "4294967296", "-preview"];
const GIT_KEYS: &[&str] = &[GIT_KEY, GIT_KEY_32];
const DISTRO_VALUES: &[&str] = &["DistributionName", "Version", "State"];

fn any_reg_value() -> impl Strategy<Value = RegValue> {
    prop_oneof![
        3 => (0u32..5).prop_map(RegValue::Dword),
        1 => any::<u32>().prop_map(RegValue::Dword),
        2 => any_path().prop_map(RegValue::String),
        2 => interesting(REG_STRINGS).prop_map(RegValue::String),
        1 => Just(RegValue::Other),
    ]
}

const DISTRO_NAMES: &[&str] = &["Ubuntu", "Debian", "docker-desktop", "Ubuntu-24.04"];

/// One value of a WSL registration: often what the WSL service writes, sometimes anything.
fn any_distro_value() -> impl Strategy<Value = (&'static str, RegValue)> {
    prop_oneof![
        3 => interesting(DISTRO_NAMES).prop_map(|name| ("DistributionName", RegValue::String(name))),
        2 => Just(("State", RegValue::Dword(1))),
        1 => Just(("Version", RegValue::Dword(2))),
        3 => (prop::sample::select(DISTRO_VALUES), any_reg_value()),
    ]
}

fn any_guid() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => interesting(GUIDS),
        1 => any_text(),
    ]
}

fn any_fake() -> impl Strategy<Value = (Fake, HostOs)> {
    let os = prop_oneof![Just(HostOs::Windows), Just(HostOs::Linux), Just(HostOs::MacOs)];
    let env = prop::collection::vec((prop::sample::select(ENV_NAMES), any_env_value()), 0..12);
    let files = prop::collection::vec(any_path(), 0..24);
    let dirs = prop::collection::vec(
        (
            interesting(INTERESTING_DIRS).prop_map(|dir| format!("{dir}\\PowerShell")),
            prop::collection::vec(prop_oneof![interesting(VERSION_DIRS), any_text()], 0..5),
        ),
        0..3,
    );
    let hive = prop_oneof![Just(RegHive::CurrentUser), Just(RegHive::LocalMachine)];
    let git_values =
        prop::collection::vec((hive, prop::sample::select(GIT_KEYS), any_reg_value()), 0..3);
    let lxss_default = prop::option::of(any_reg_value());
    let distros = prop::option::of(prop::collection::vec(
        (any_guid(), prop::collection::vec(any_distro_value(), 0..5)),
        0..6,
    ));
    let passwd = prop::option::of(any_path());
    let etc_shells =
        prop::option::of(prop::collection::vec(any_path(), 0..8).prop_map(|l| l.join("\n")));
    // `(every file exists, start from a machine's standard environment)`.
    // Then `(drive C: is not local, drive D: is not local)`.
    let flags = (
        prop::bool::weighted(0.15),
        any::<bool>(),
        prop::bool::weighted(0.1),
        prop::bool::weighted(0.2),
    );

    (os, env, files, dirs, git_values, lxss_default, distros, passwd, etc_shells, flags).prop_map(
        |(
            os,
            env,
            files,
            dirs,
            git_values,
            lxss_default,
            distros,
            passwd,
            etc_shells,
            (all_files, standard_env, c_remote, d_remote),
        )| {
            let base = match (standard_env, os) {
                (false, _) => Fake::default(),
                (true, HostOs::Windows) => Fake::windows(),
                (true, HostOs::Linux | HostOs::MacOs) => Fake::unix(),
            };
            let mut fake =
                Fake { windows: os == HostOs::Windows, all_files, passwd, etc_shells, ..base };
            if c_remote {
                fake = fake.remote_drive('C');
            }
            if d_remote {
                fake = fake.remote_drive('D');
            }
            for (name, value) in env {
                fake = fake.env(name, &value);
            }
            for path in files {
                fake = fake.file(&path);
            }
            for (parent, names) in dirs {
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                fake = fake.dir(&parent, &names);
            }
            for (hive, key, value) in git_values {
                fake = fake.value(hive, key, "InstallPath", value);
            }
            if let Some(value) = lxss_default {
                fake = fake.value(RegHive::CurrentUser, LXSS, "DefaultDistribution", value);
            }
            if let Some(distros) = distros {
                let guids: Vec<&str> = distros.iter().map(|(guid, _)| guid.as_str()).collect();
                fake = fake.subkeys(RegHive::CurrentUser, LXSS, &guids);
                for (guid, values) in &distros {
                    for (name, value) in values {
                        fake = fake.value(
                            RegHive::CurrentUser,
                            &format!("{LXSS}\\{guid}"),
                            name,
                            value.clone(),
                        );
                    }
                }
            }
            (fake, os)
        },
    )
}

/// The property test below is only worth something if the generated views reach every rule.
/// With a fixed seed, the generator must produce every kind of profile on every OS.
#[test]
fn the_generator_reaches_every_kind_of_profile() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let strategy = any_fake();
    let mut seen = BTreeSet::new();
    let mut warned = false;
    for _ in 0..3000 {
        let (fake, os) = strategy.new_tree(&mut runner).expect("the strategy generates").current();
        let detection = detect_with(&fake, os);
        warned |= detection.warnings.iter().any(|warning| warning.contains("Lxss"));
        for found in detection.profiles {
            seen.insert(format!(
                "{os:?} {:?} {:?} hidden={}",
                found.source, found.family, found.hidden
            ));
        }
    }
    let mut expected: Vec<String> = [
        "HostShell Pwsh",
        "HostShell WindowsPowerShell",
        "HostShell Cmd",
        "GitBash Bash",
        "Msys2 Bash",
        "Wsl Other",
    ]
    .iter()
    .map(|kind| format!("Windows {kind} hidden=false"))
    .collect();
    expected.push("Windows Wsl Other hidden=true".to_owned());
    for os in ["Linux", "MacOs"] {
        for family in ["Bash", "Zsh", "Fish", "Pwsh", "Other"] {
            expected.push(format!("{os} HostShell {family} hidden=false"));
        }
    }
    for kind in &expected {
        assert!(seen.contains(kind), "never generated: {kind}; seen: {seen:#?}");
    }
    assert_eq!(seen.len(), expected.len(), "unexpected kinds: {seen:#?}");
    assert!(warned, "no generated registry produced a warning");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Brief, required test 6, plus the invariants `Detection` documents.
    #[test]
    fn arbitrary_views_never_panic_and_keep_the_invariants((fake, os) in any_fake()) {
        let detection = detect_with(&fake, os);

        // Deterministic.
        prop_assert_eq!(&detect_with(&fake, os), &detection);

        // On Windows, only drive paths on local drives are ever touched.
        if os == HostOs::Windows {
            for path in fake.probed.borrow().iter() {
                prop_assert!(Fake::drive_of(path).is_some(), "not a drive path: {path:?}");
                prop_assert!(!fake.on_remote_drive(path), "on a drive that is not local: {path:?}");
            }
        }

        // Unique ids.
        let unique: BTreeSet<&str> = ids(&detection).into_iter().collect();
        prop_assert_eq!(unique.len(), detection.profiles.len());

        // The default names a visible profile, and exists whenever one does.
        match &detection.default_id {
            Some(id) => prop_assert!(detection.profiles.iter().any(|p| &p.id == id && !p.hidden)),
            None => prop_assert!(detection.profiles.iter().all(|p| p.hidden)),
        }

        let mut programs = BTreeSet::new();
        for found in &detection.profiles {
            prop_assert_eq!(&found.launch.cwd, &None);
            prop_assert!(!found.name.is_empty());
            prop_assert!(!found.name.chars().any(char::is_control), "{:?}", found.name);
            prop_assert!(!found.hidden || found.note.is_some(), "hidden without a note: {}", found.id);
            match &found.launch.env {
                ExecEnv::Host => {
                    let program = &found.launch.program;
                    prop_assert!(found.id.starts_with("host:"));
                    prop_assert_ne!(found.source, ProfileSource::Wsl);
                    prop_assert!(fake.all_files || fake.files.contains(&fake.key(program)), "{program:?}");
                    prop_assert!(!found.hidden);
                    // One profile per executable.
                    let key = if os == HostOs::Windows {
                        let key = fake.key(program).replace('/', "\\");
                        key.strip_prefix(r"\\?\").unwrap_or(&key).to_owned()
                    } else {
                        program.clone()
                    };
                    prop_assert!(programs.insert(key), "{program:?}");
                    if os == HostOs::Windows {
                        let rest = program.strip_prefix(r"\\?\").unwrap_or(program);
                        prop_assert_eq!(rest.as_bytes().get(1..3), Some(br":\".as_slice()), "{:?}", program);
                        if found.family == ShellFamily::Bash {
                            // Never `System32\bash.exe` or the Store alias: a Bash is only
                            // ever `bin\bash.exe` under an installation root.
                            prop_assert!(program.to_lowercase().ends_with(r"\bin\bash.exe"), "{program:?}");
                            prop_assert!(!program.to_lowercase().ends_with(r"\system32\bash.exe"));
                            prop_assert!(!program.to_lowercase().ends_with(r"\windowsapps\bash.exe"));
                        }
                    } else {
                        prop_assert!(program.starts_with('/'), "{program:?}");
                        prop_assert_eq!(found.source, ProfileSource::HostShell);
                    }
                }
                ExecEnv::Wsl { distro } => {
                    // Only Windows has WSL, and a WSL profile names the distribution only.
                    prop_assert_eq!(os, HostOs::Windows);
                    prop_assert_eq!(found.source, ProfileSource::Wsl);
                    prop_assert_eq!(found.family, ShellFamily::Other);
                    prop_assert_eq!(&found.id, &format!("wsl:{distro}"));
                    prop_assert!(found.launch.program.is_empty());
                    prop_assert!(found.launch.args.is_empty());
                    // A plain short name: nothing that could pass for an option or
                    // disguise a list entry.
                    prop_assert!((1..=64).contains(&distro.len()), "{distro:?}");
                    prop_assert!(
                        distro.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)),
                        "{distro:?}"
                    );
                    prop_assert!(!distro.starts_with(['-', '.']), "{distro:?}");
                }
            }
        }
    }
}
