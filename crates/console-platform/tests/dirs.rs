//! Tests for `console_platform::dirs` (spec §10.1 "Platform locations"; §11.4: a non-stable
//! channel has its own data directory).
//!
//! The resolver tests run for all three platforms on every host: the resolvers are pure
//! functions of an environment lookup.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use console_platform::dirs::{Dirs, DirsError, resolve_linux, resolve_macos, resolve_windows};
use console_protocol::Channel;

/// A fixed environment.
fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let vars: HashMap<String, OsString> =
        vars.iter().map(|(name, value)| ((*name).to_owned(), OsString::from(value))).collect();
    move |name| vars.get(name).cloned()
}

/// The four locations as exact strings, so separators are compared too.
fn strings(dirs: &Dirs) -> [Option<String>; 4] {
    let text = |path: &PathBuf| path.to_str().expect("UTF-8 path").to_owned();
    [
        Some(text(&dirs.config)),
        Some(text(&dirs.data)),
        Some(text(&dirs.logs)),
        dirs.runtime.as_ref().map(text),
    ]
}

fn expect(config: &str, data: &str, logs: &str, runtime: Option<&str>) -> [Option<String>; 4] {
    [Some(config.into()), Some(data.into()), Some(logs.into()), runtime.map(Into::into)]
}

const WINDOWS_ENV: [(&str, &str); 3] = [
    ("APPDATA", r"C:\Users\ada\AppData\Roaming"),
    ("LOCALAPPDATA", r"C:\Users\ada\AppData\Local"),
    ("USERPROFILE", r"C:\Users\ada"),
];
const MACOS_ENV: [(&str, &str); 2] =
    [("HOME", "/Users/ada"), ("TMPDIR", "/var/folders/zz/abc123/T/")];
const LINUX_ENV: [(&str, &str); 5] = [
    ("HOME", "/home/ada"),
    ("XDG_CONFIG_HOME", "/xdg/config"),
    ("XDG_DATA_HOME", "/xdg/data"),
    ("XDG_STATE_HOME", "/xdg/state"),
    ("XDG_RUNTIME_DIR", "/run/user/1000"),
];

// --- brief test 1: exactly the spec §10.1 table ----------------------------------------------

#[test]
fn windows_locations_match_the_spec_table() {
    let dirs = resolve_windows(&env(&WINDOWS_ENV), &Channel::stable()).unwrap();
    assert_eq!(
        strings(&dirs),
        expect(
            r"C:\Users\ada\AppData\Roaming\Console",
            r"C:\Users\ada\AppData\Local\Console",
            r"C:\Users\ada\AppData\Local\Console\logs",
            None, // named objects (spec §6.5, §6.7)
        )
    );
}

#[test]
fn windows_falls_back_to_the_profile_directory() {
    let dirs = resolve_windows(&env(&[("USERPROFILE", r"D:\Profiles\ada")]), &Channel::stable());
    assert_eq!(
        strings(&dirs.unwrap()),
        expect(
            r"D:\Profiles\ada\AppData\Roaming\Console",
            r"D:\Profiles\ada\AppData\Local\Console",
            r"D:\Profiles\ada\AppData\Local\Console\logs",
            None,
        )
    );
    // A trailing separator in the variable does not double up.
    let dirs = resolve_windows(
        &env(&[("APPDATA", r"C:\Roaming\"), ("LOCALAPPDATA", r"C:\Local\")]),
        &Channel::stable(),
    );
    assert_eq!(
        strings(&dirs.unwrap()),
        expect(r"C:\Roaming\Console", r"C:\Local\Console", r"C:\Local\Console\logs", None)
    );
}

#[test]
fn windows_without_any_location_is_an_error() {
    let error = resolve_windows(&env(&[]), &Channel::stable()).unwrap_err();
    assert!(matches!(error, DirsError::MissingEnv("APPDATA")), "{error:?}");
    // Relative and empty values are not locations.
    let error = resolve_windows(
        &env(&[("APPDATA", r"Roaming"), ("LOCALAPPDATA", ""), ("USERPROFILE", r"ada")]),
        &Channel::stable(),
    )
    .unwrap_err();
    assert!(matches!(error, DirsError::MissingEnv(_)), "{error:?}");
}

#[test]
fn macos_locations_match_the_spec_table() {
    let dirs = resolve_macos(&env(&MACOS_ENV), &Channel::stable()).unwrap();
    assert_eq!(
        strings(&dirs),
        expect(
            "/Users/ada/Library/Application Support/Console",
            "/Users/ada/Library/Application Support/Console",
            "/Users/ada/Library/Logs/Console",
            // ADR-019: the per-user temporary directory plus `console`.
            Some("/var/folders/zz/abc123/T/console"),
        )
    );
    let error = resolve_macos(&env(&[("TMPDIR", "/tmp")]), &Channel::stable()).unwrap_err();
    assert!(matches!(error, DirsError::MissingEnv("HOME")), "{error:?}");
    // No per-user temporary directory, or a relative one: no runtime directory.
    for tmpdir in [None, Some("T")] {
        let mut vars = vec![("HOME", "/Users/ada")];
        vars.extend(tmpdir.map(|value| ("TMPDIR", value)));
        let error = resolve_macos(&env(&vars), &Channel::stable()).unwrap_err();
        assert!(matches!(error, DirsError::MissingEnv("TMPDIR")), "{error:?}");
    }
}

#[test]
fn linux_locations_match_the_spec_table() {
    let dirs = resolve_linux(&env(&LINUX_ENV), None, &Channel::stable()).unwrap();
    assert_eq!(
        strings(&dirs),
        expect(
            "/xdg/config/console",
            "/xdg/data/console",
            "/xdg/state/console",
            Some("/run/user/1000/console"),
        )
    );
    // XDG_RUNTIME_DIR wins over the logind directory.
    let logind = Path::new("/run/user/4242");
    let dirs = resolve_linux(&env(&LINUX_ENV), Some(logind), &Channel::stable()).unwrap();
    assert_eq!(dirs.runtime.as_deref().and_then(Path::to_str), Some("/run/user/1000/console"));
}

#[test]
fn linux_uses_the_xdg_defaults_when_variables_are_unset() {
    let dirs = resolve_linux(&env(&[("HOME", "/home/ada")]), None, &Channel::stable()).unwrap();
    assert_eq!(
        strings(&dirs),
        expect(
            "/home/ada/.config/console",
            "/home/ada/.local/share/console",
            "/home/ada/.local/state/console",
            // ADR-019, last resort: a directory only the user can create.
            Some("/home/ada/.local/state/console/run"),
        )
    );
}

#[test]
fn linux_runtime_directory_follows_adr_019() {
    // Without XDG_RUNTIME_DIR: the logind directory, when the caller found it.
    let logind = Path::new("/run/user/1000");
    let home = [("HOME", "/home/ada")];
    let dirs = resolve_linux(&env(&home), Some(logind), &Channel::stable()).unwrap();
    assert_eq!(dirs.runtime.as_deref().and_then(Path::to_str), Some("/run/user/1000/console"));
    // Without either: `$XDG_STATE_HOME/console/run`.
    let state = [("HOME", "/home/ada"), ("XDG_STATE_HOME", "/xdg/state")];
    let dirs = resolve_linux(&env(&state), None, &Channel::stable()).unwrap();
    assert_eq!(dirs.runtime.as_deref().and_then(Path::to_str), Some("/xdg/state/console/run"));
}

#[test]
fn linux_ignores_empty_and_relative_xdg_values() {
    // XDG Base Directory Specification: relative paths are invalid and must be ignored.
    let dirs = resolve_linux(
        &env(&[
            ("HOME", "/home/ada"),
            ("XDG_CONFIG_HOME", ""),
            ("XDG_DATA_HOME", "relative/data"),
            ("XDG_STATE_HOME", "/xdg/state"),
            ("XDG_RUNTIME_DIR", "run"),
        ]),
        None,
        &Channel::stable(),
    )
    .unwrap();
    assert_eq!(
        strings(&dirs),
        expect(
            "/home/ada/.config/console",
            "/home/ada/.local/share/console",
            "/xdg/state/console",
            Some("/xdg/state/console/run"),
        )
    );
}

#[test]
fn linux_needs_home_only_for_the_fallbacks() {
    let mut vars = LINUX_ENV.to_vec();
    vars.retain(|(name, _)| *name != "HOME");
    assert!(resolve_linux(&env(&vars), None, &Channel::stable()).is_ok());
    vars.retain(|(name, _)| *name != "XDG_DATA_HOME");
    let error = resolve_linux(&env(&vars), None, &Channel::stable()).unwrap_err();
    assert!(matches!(error, DirsError::MissingEnv("HOME")), "{error:?}");
}

// --- brief test 2: a non-stable channel never touches the stable channel's directories -------

#[test]
fn non_stable_channels_use_sibling_directories() {
    let dev = Channel::dev();
    assert_eq!(
        strings(&resolve_windows(&env(&WINDOWS_ENV), &dev).unwrap()),
        expect(
            r"C:\Users\ada\AppData\Roaming\Console-dev",
            r"C:\Users\ada\AppData\Local\Console-dev",
            r"C:\Users\ada\AppData\Local\Console-dev\logs",
            None,
        )
    );
    // The runtime directory is the one exception (ADR-019): one directory for all channels,
    // with the channel in the file names.
    assert_eq!(
        strings(&resolve_macos(&env(&MACOS_ENV), &dev).unwrap()),
        expect(
            "/Users/ada/Library/Application Support/Console-dev",
            "/Users/ada/Library/Application Support/Console-dev",
            "/Users/ada/Library/Logs/Console-dev",
            Some("/var/folders/zz/abc123/T/console"),
        )
    );
    assert_eq!(
        strings(&resolve_linux(&env(&LINUX_ENV), None, &dev).unwrap()),
        expect(
            "/xdg/config/console-dev",
            "/xdg/data/console-dev",
            "/xdg/state/console-dev",
            Some("/run/user/1000/console"),
        )
    );
}

/// Whether one location is the other or lies inside it, in either platform's syntax.
fn overlaps(a: &str, b: &str) -> bool {
    let inside = |inner: &str, outer: &str| {
        inner == outer
            || inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
    };
    inside(a, b) || inside(b, a)
}

/// Config, data, and logs: what a channel stores.
fn stored(dirs: &Dirs) -> [String; 3] {
    let [config, data, logs, _runtime] = strings(dirs);
    [config.unwrap(), data.unwrap(), logs.unwrap()]
}

#[test]
fn no_channel_overlaps_another_channels_directories() {
    // Names chosen to provoke prefix confusion with "stable", "console", and each other.
    let names =
        ["stable", "preview", "dev", "s", "stable-2", "console", "logs", "run", "t-1", "t-10"];
    let channels: Vec<Channel> = names.iter().map(|name| Channel::new(*name).unwrap()).collect();
    let linux_fallback = [("HOME", "/home/ada")];
    let root = Path::new("root");
    type Resolver = Box<dyn Fn(&Channel) -> Dirs>;
    let resolvers: [(&str, Resolver); 5] = [
        ("windows", Box::new(|c| resolve_windows(&env(&WINDOWS_ENV), c).unwrap())),
        ("macos", Box::new(|c| resolve_macos(&env(&MACOS_ENV), c).unwrap())),
        ("linux", Box::new(|c| resolve_linux(&env(&LINUX_ENV), None, c).unwrap())),
        (
            "linux fallback",
            Box::new(move |c| resolve_linux(&env(&linux_fallback), None, c).unwrap()),
        ),
        ("under_root", Box::new(move |c| Dirs::under_root(root, c))),
    ];
    for (platform, resolve) in &resolvers {
        for first in &channels {
            for second in channels.iter().filter(|second| *second != first) {
                for a in &stored(&resolve(first)) {
                    for b in &stored(&resolve(second)) {
                        assert!(
                            !overlaps(a, b),
                            "{platform}: channel {first} uses {a}, channel {second} uses {b}"
                        );
                    }
                }
                // ADR-019: every channel shares the one runtime directory.
                assert_eq!(resolve(first).runtime, resolve(second).runtime, "{platform}");
            }
        }
    }
}

// --- for_channel and under_root on this host -------------------------------------------------

#[test]
fn for_channel_uses_this_platforms_resolver() {
    let lookup = |name: &str| std::env::var_os(name);
    let channel = Channel::dev();
    #[cfg(windows)]
    let expected = resolve_windows(&lookup, &channel);
    #[cfg(target_os = "macos")]
    let expected = resolve_macos(&lookup, &channel);
    #[cfg(not(any(windows, target_os = "macos")))]
    let expected = {
        let logind = PathBuf::from(format!("/run/user/{}", rustix::process::geteuid().as_raw()));
        resolve_linux(&lookup, logind.is_dir().then_some(logind.as_path()), &channel)
    };
    let dirs = Dirs::for_channel(&channel).unwrap();
    assert_eq!(dirs, expected.unwrap());
    assert_eq!(dirs.runtime.is_none(), cfg!(windows));
    for path in [&dirs.config, &dirs.data, &dirs.logs] {
        assert!(path.is_absolute(), "{}", path.display());
    }
}

#[test]
fn under_root_keeps_everything_under_the_root() {
    let root = tempfile::tempdir().unwrap();
    let dirs = Dirs::under_root(root.path(), &Channel::stable());
    let base = root.path().join("console");
    assert_eq!(dirs.config, base.join("config"));
    assert_eq!(dirs.data, base.join("data"));
    assert_eq!(dirs.logs, base.join("logs"));
    let runtime = if cfg!(windows) { None } else { Some(root.path().join("run")) };
    assert_eq!(dirs.runtime, runtime);
    let dev = Dirs::under_root(root.path(), &Channel::dev());
    assert_eq!(dev.data, root.path().join("console-dev").join("data"));
    assert_eq!(dev.runtime, runtime);
}

// --- brief test 3: create_all makes directories only the current user can access -------------

fn all(dirs: &Dirs) -> Vec<&PathBuf> {
    [&dirs.config, &dirs.data, &dirs.logs].into_iter().chain(&dirs.runtime).collect()
}

/// A temporary root for [`Dirs::under_root`]. On Linux and macOS it is private to the user, as
/// the real parents of the runtime directory are (`$XDG_RUNTIME_DIR`, `/run/user/<uid>`):
/// `<root>/run` is refused under a parent that others can write (ADR-019), and a plain
/// `tempfile::tempdir()` is created `0777 & !umask`, group-writable under `umask 002`.
fn private_root() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::Permissions::from_mode(0o700);
        let root = tempfile::Builder::new().permissions(mode).tempdir().unwrap();
        let mode = std::fs::metadata(root.path()).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "the umask removed owner bits");
        root
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().unwrap()
    }
}

#[test]
fn create_all_creates_private_directories() {
    let root = private_root();
    let dirs = Dirs::under_root(root.path(), &Channel::dev());
    dirs.create_all().unwrap();
    for dir in all(&dirs) {
        assert!(dir.is_dir(), "{}", dir.display());
        private::assert_user_only_dir(dir);
    }
    // Idempotent, and it keeps what is inside.
    let marker = dirs.data.join("marker");
    std::fs::write(&marker, b"x").unwrap();
    dirs.create_all().unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    private::assert_user_only_file(&marker);
}

#[test]
fn create_all_tightens_an_existing_directory() {
    let root = private_root();
    let dirs = Dirs::under_root(root.path(), &Channel::dev());
    // Created by something else, with whatever the parent directory hands down.
    std::fs::create_dir_all(&dirs.data).unwrap();
    private::widen(&dirs.data);
    dirs.create_all().unwrap();
    for dir in all(&dirs) {
        private::assert_user_only_dir(dir);
    }
}

#[test]
fn create_all_refuses_a_file_in_the_way() {
    let root = tempfile::tempdir().unwrap();
    let dirs = Dirs::under_root(root.path(), &Channel::dev());
    std::fs::create_dir_all(dirs.config.parent().unwrap()).unwrap();
    std::fs::write(&dirs.config, b"not a directory").unwrap();
    let error = dirs.create_all().unwrap_err();
    assert!(matches!(error, DirsError::NotOwned { .. } | DirsError::Create { .. }), "{error:?}");
}

/// ADR-019: a runtime directory that is not private is refused and left exactly as it was.
#[cfg(unix)]
#[test]
fn create_all_refuses_a_runtime_directory_that_is_not_private() {
    use std::os::unix::fs::PermissionsExt;

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let chmod = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    // Wrong mode.
    let root = private_root();
    let dirs = Dirs::under_root(root.path(), &Channel::dev());
    let runtime = dirs.runtime.clone().expect("runtime directory");
    std::fs::create_dir(&runtime).unwrap();
    chmod(&runtime, 0o755);
    let error = dirs.create_all().unwrap_err();
    assert!(
        matches!(&error, DirsError::InsecureRuntimeDir { path } if *path == runtime),
        "{error:?}"
    );
    assert_eq!(mode(&runtime), 0o755, "the directory was repaired instead of refused");

    // Right mode, but a parent that others can write: they could swap the directory. 0o775 is
    // what `umask 002` makes, 0o1777 is `/tmp`.
    chmod(&runtime, 0o700);
    for parent_mode in [0o777, 0o775, 0o757, 0o1777] {
        chmod(root.path(), parent_mode);
        let error = dirs.create_all().unwrap_err();
        assert!(
            matches!(&error, DirsError::InsecureRuntimeDir { path } if path == root.path()),
            "{parent_mode:o}: {error:?}"
        );
        assert_eq!(mode(root.path()), parent_mode, "the parent was repaired instead of refused");
    }
    chmod(root.path(), 0o700);
    dirs.create_all().unwrap();

    // A symlink to a private directory is not a private directory.
    let root = private_root();
    let dirs = Dirs::under_root(root.path(), &Channel::dev());
    let runtime = dirs.runtime.clone().expect("runtime directory");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    chmod(&elsewhere, 0o700);
    std::os::unix::fs::symlink(&elsewhere, &runtime).unwrap();
    let error = dirs.create_all().unwrap_err();
    assert!(
        matches!(&error, DirsError::InsecureRuntimeDir { path } if *path == runtime),
        "{error:?}"
    );
}

#[cfg(unix)]
mod private {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    /// Mode `0700`, owned by the current user (spec §10.1).
    pub fn assert_user_only_dir(dir: &Path) {
        let metadata = std::fs::metadata(dir).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o700, "{}", dir.display());
        assert_eq!(metadata.uid(), rustix::process::geteuid().as_raw());
    }

    /// Files are not `create_all`'s business on unix; the directory mode already shuts
    /// everybody else out.
    pub fn assert_user_only_file(_file: &Path) {}

    /// Makes the directory world-accessible.
    pub fn widen(dir: &Path) {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cfg(windows)]
mod private {
    //! Reads the security descriptor back from the file system, independently of the code
    //! under test: SDDL text from the system, the user's SID from `whoami`.

    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    use windows::core::{PCWSTR, PWSTR};

    /// Console tools run without a window: the machine is in use (COMMON.md).
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// The current user's SID, as `whoami` prints it.
    fn user_sid() -> String {
        let output = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        let sid = text.trim().rsplit(',').next().unwrap().trim_matches('"').to_owned();
        assert!(sid.starts_with("S-1-"), "unexpected whoami output: {text}");
        sid
    }

    /// Owner and DACL of `path` in SDDL.
    fn sddl(path: &Path) -> String {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` is NUL-terminated and `descriptor` is a valid out-pointer.
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                information,
                None,
                None,
                None,
                None,
                &mut descriptor,
            )
        };
        assert_eq!(status, ERROR_SUCCESS, "GetNamedSecurityInfoW({})", path.display());
        let mut text = PWSTR::null();
        // SAFETY: `descriptor` is the valid descriptor returned above; `text` is a valid
        // out-pointer.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                information,
                &mut text,
                None,
            )
        }
        .unwrap();
        // SAFETY: on success `text` is a NUL-terminated string.
        let sddl = unsafe { text.to_string() }.unwrap();
        // SAFETY: both were allocated by the system with `LocalAlloc` and are not used again.
        unsafe {
            LocalFree(Some(HLOCAL(text.0.cast())));
            LocalFree(Some(HLOCAL(descriptor.0)));
        }
        sddl
    }

    /// Splits `O:<owner>D:<flags>(ace)(ace)…` into owner, DACL flags, and entries.
    fn parse(sddl: &str) -> (String, String, Vec<String>) {
        let rest = sddl.strip_prefix("O:").unwrap_or_else(|| panic!("no owner in {sddl}"));
        let (owner, dacl) = rest.split_once("D:").unwrap_or_else(|| panic!("no DACL in {sddl}"));
        let (flags, entries) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
        let entries = entries
            .split_terminator(')')
            .map(|entry| entry.trim_start_matches('(').to_owned())
            .collect();
        (owner.to_owned(), flags.to_owned(), entries)
    }

    /// Spec §10.1: "DACL owned by and granting access only to the user". The DACL is
    /// protected, so nothing is inherited from the parent, and its single entry grants full
    /// access to the user and is inherited by files and subdirectories.
    pub fn assert_user_only_dir(dir: &Path) {
        let sid = user_sid();
        let text = sddl(dir);
        let (owner, flags, entries) = parse(&text);
        assert_eq!(owner, sid, "owner of {}: {text}", dir.display());
        assert!(flags.contains('P'), "DACL of {} is not protected: {text}", dir.display());
        assert_eq!(entries, [format!("A;OICI;FA;;;{sid}")], "DACL of {}: {text}", dir.display());
    }

    /// A file created inside inherits the user's entry and nothing else.
    pub fn assert_user_only_file(file: &Path) {
        let sid = user_sid();
        let text = sddl(file);
        let (_, _, entries) = parse(&text);
        assert_eq!(entries, [format!("A;ID;FA;;;{sid}")], "DACL of {}: {text}", file.display());
    }

    /// Lets everybody read the directory.
    pub fn widen(dir: &Path) {
        let status = Command::new("icacls")
            .arg(dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)RX"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let text = sddl(dir);
        assert!(text.contains(";;;WD)"), "Everyone was not granted access: {text}");
    }
}
