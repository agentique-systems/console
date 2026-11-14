//! `console_platform::profiles::detect` against the machine the tests run on (brief M1-08,
//! required test 5; spec §10.5, §17 Scenario A).
//!
//! Expectations are derived from facts read independently of the code under test (the
//! filesystem through `std::fs`, the registry through two direct reads), so the test is exact
//! on the development machine and still valid elsewhere. A precondition that is absent prints
//! a visible `SKIP` line. Nothing here starts a process; `wsl.exe` is never called.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_domain::ExecEnv;
use console_platform::profiles::{
    Detection, HostOs, HostSystem, ProfileSource, ShellFamily, SystemView, detect, detect_with,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::PCWSTR;

const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
/// Brief M1-08: detection "returns in under 200 ms".
const BUDGET: Duration = Duration::from_millis(200);

/// A `REG_SZ` value under HKCU, read without the code under test.
fn hkcu_string(key: &str, name: &str) -> Option<String> {
    let wide = |text: &str| text.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (key, name) = (wide(key), wide(name));
    let mut data = vec![0u16; 1024];
    let mut byte_len = u32::try_from(data.len() * 2).ok()?;
    // SAFETY: `key` and `name` are NUL-terminated UTF-16 strings that outlive the call; `data`
    // is a writable buffer of `byte_len` bytes; `byte_len` is a live local.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let units = &data[..(byte_len as usize / 2).min(data.len())];
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    Some(String::from_utf16_lossy(&units[..end]))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn same_path(a: &str, b: &Path) -> bool {
    a.eq_ignore_ascii_case(&b.to_string_lossy())
}

fn describe(detection: &Detection) {
    println!("detect() on this machine (default: {:?}):", detection.default_id);
    for profile in &detection.profiles {
        println!(
            "  {:<22} {:<24} {:?}/{:?} hidden={} version={:?} note={:?} program={:?} args={:?}",
            profile.id,
            profile.name,
            profile.family,
            profile.source,
            profile.hidden,
            profile.version,
            profile.note,
            profile.launch.program,
            profile.launch.args,
        );
    }
    for warning in &detection.warnings {
        println!("  warning: {warning}");
    }
}

#[test]
fn detect_finds_this_machines_shells_and_defaults_to_powershell_7() {
    let detection = detect();
    describe(&detection);
    let find = |id: &str| detection.profiles.iter().find(|profile| profile.id == id);

    // Windows PowerShell and cmd are part of every Windows installation.
    let system_root = env_path("SystemRoot").expect("SystemRoot is set on Windows");
    let windows_powershell =
        find("host:powershell").expect("Windows PowerShell is detected on every Windows");
    assert_eq!(windows_powershell.family, ShellFamily::WindowsPowerShell);
    assert!(same_path(
        &windows_powershell.launch.program,
        &system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
    ));
    let version = windows_powershell.version.as_deref().unwrap_or_default();
    assert!(
        version.starts_with("5."),
        "Windows PowerShell reports its engine version: {version:?}"
    );

    let cmd = find("host:cmd").expect("cmd is detected on every Windows");
    assert_eq!(cmd.family, ShellFamily::Cmd);
    assert!(Path::new(&cmd.launch.program).is_file());
    assert!(cmd.version.is_some(), "cmd.exe carries a version resource");

    // PowerShell 7 as a dotnet global tool (this machine has no MSI installation).
    let dotnet_pwsh = env_path("USERPROFILE").map(|home| home.join(r".dotnet\tools\pwsh.exe"));
    match dotnet_pwsh.filter(|path| path.is_file()) {
        Some(dotnet_pwsh) => {
            let pwsh = find("host:pwsh").expect("pwsh installed as a dotnet tool is detected");
            assert_eq!(pwsh.family, ShellFamily::Pwsh);
            assert_eq!(pwsh.source, ProfileSource::HostShell);
            let program = Path::new(&pwsh.launch.program);
            assert!(program.is_absolute(), "{program:?}");
            assert!(program.file_name().is_some_and(|name| name.eq_ignore_ascii_case("pwsh.exe")));
            // The dotnet-tool location, unless another pwsh comes earlier in the probe order.
            let earlier = std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("pwsh.exe"))
                .find(|candidate| std::fs::symlink_metadata(candidate).is_ok());
            match earlier {
                Some(first) => assert!(
                    same_path(&pwsh.launch.program, &first),
                    "expected the first pwsh on PATH {first:?}, got {program:?}"
                ),
                None => assert!(same_path(&pwsh.launch.program, &dotnet_pwsh)),
            }
            println!(
                "pwsh at the dotnet-tool location: {}",
                same_path(&pwsh.launch.program, &dotnet_pwsh)
            );
            assert!(
                pwsh.version.as_deref().is_some_and(|v| v.starts_with('7')),
                "{:?}",
                pwsh.version
            );
        }
        None => println!("SKIP: no pwsh dotnet global tool on this machine"),
    }

    // Spec §10.5: PowerShell 7 if installed, otherwise Windows PowerShell.
    let expected_default =
        if find("host:pwsh").is_some() { "host:pwsh" } else { "host:powershell" };
    assert_eq!(detection.default_id.as_deref(), Some(expected_default));

    // Git Bash at the installer's default location.
    let git_bash = env_path("ProgramFiles").map(|dir| dir.join(r"Git\bin\bash.exe"));
    match git_bash.filter(|path| path.is_file()) {
        Some(git_bash) => {
            let found = find("host:git-bash").expect("an installed Git Bash is detected");
            assert_eq!(found.family, ShellFamily::Bash);
            assert_eq!(found.source, ProfileSource::GitBash);
            assert!(same_path(&found.launch.program, &git_bash), "{:?}", found.launch.program);
        }
        None => println!("SKIP: no Git for Windows under %ProgramFiles% on this machine"),
    }

    // The WSL launcher is on PATH twice on this machine (System32 and the Store alias); it is
    // never a Bash, and no profile points into those directories with a Bash.
    for profile in &detection.profiles {
        let program = profile.launch.program.to_lowercase();
        assert!(!program.ends_with(r"\system32\bash.exe"), "{}", profile.id);
        assert!(!program.ends_with(r"\windowsapps\bash.exe"), "{}", profile.id);
        if profile.launch.env == ExecEnv::Host {
            assert!(
                std::fs::symlink_metadata(&profile.launch.program).is_ok(),
                "{} points at a file that does not exist: {program}",
                profile.id
            );
        }
    }

    // The registered WSL distributions, from the registry only.
    let default_distro = hkcu_string(LXSS, "DefaultDistribution")
        .and_then(|guid| hkcu_string(&format!("{LXSS}\\{guid}"), "DistributionName"));
    match default_distro {
        Some(name) => {
            let found =
                find(&format!("wsl:{name}")).expect("the default WSL distribution is detected");
            assert_eq!(found.source, ProfileSource::Wsl);
            assert_eq!(found.launch.env, ExecEnv::Wsl { distro: name.clone() });
            assert_eq!(found.launch.program, "", "the session host resolves the shell (spec §6.8)");
            assert_eq!(found.family, ShellFamily::Other);
        }
        None => println!("SKIP: no WSL distribution is registered for this user"),
    }
    for profile in detection.profiles.iter().filter(|p| p.source == ProfileSource::Wsl) {
        assert!(matches!(profile.launch.env, ExecEnv::Wsl { .. }), "{}", profile.id);
        if profile.id.to_lowercase().starts_with("wsl:docker-desktop") {
            assert!(profile.hidden, "{} is a utility distribution", profile.id);
        }
    }

    // The real system gives the same answer twice.
    assert_eq!(detect(), detection);
}

/// Spec §6.6: sessions are spawned with a rebuilt environment, which can differ from the
/// environment of a long-running daemon. A caller passes that environment in, and then the
/// process environment is not consulted at all.
#[test]
fn an_explicit_environment_replaces_the_process_environment() {
    let system_root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");

    // Names compare without case, as on Windows; a name given twice keeps its last value.
    let explicit = HostSystem::with_env([
        ("Path", r"C:\first"),
        ("PATH", r"C:\last"),
        ("SystemRoot", system_root.as_str()),
    ]);
    assert_eq!(explicit.env("path").as_deref(), Some(r"C:\last"));
    assert_eq!(explicit.env("SYSTEMROOT").as_deref(), Some(system_root.as_str()));
    // Set in this process (it is how the tests find their profile directory), absent from
    // the explicit environment: not visible.
    assert!(std::env::var_os("USERPROFILE").is_some());
    assert_eq!(explicit.env("USERPROFILE"), None);
    assert_eq!(HostSystem::with_env::<_, &str, &str>([]).env("SystemRoot"), None);
    // The process view still reads the process.
    assert_eq!(HostSystem::new().env("SystemRoot").as_deref(), Some(system_root.as_str()));
    assert_eq!(HostSystem::new().env("a=b"), None);
    assert_eq!(HostSystem::new().env(""), None);

    // Detection through it: with only `SystemRoot`, no PATH, and no profile directories, the
    // shells at fixed system locations are found and PowerShell 7 as a dotnet tool is not.
    let bare = detect_with(
        &HostSystem::with_env([("SystemRoot", system_root.as_str())]),
        HostOs::current(),
    );
    describe(&bare);
    assert!(bare.profiles.iter().any(|profile| profile.id == "host:powershell"));
    assert!(bare.profiles.iter().any(|profile| profile.id == "host:cmd"));
    let dotnet_pwsh = env_path("USERPROFILE").map(|home| home.join(r".dotnet\tools\pwsh.exe"));
    let Some(dotnet_pwsh) = dotnet_pwsh.filter(|path| path.is_file()) else {
        println!("SKIP: no pwsh dotnet global tool on this machine");
        return;
    };
    assert!(
        !bare.profiles.iter().any(|p| same_path(&p.launch.program, &dotnet_pwsh)),
        "the process environment leaked into a detection with an explicit environment"
    );

    // Adding the profile directory to the explicit environment brings it back, through the
    // dotnet-tools probe rather than PATH.
    let user_profile = std::env::var("USERPROFILE").expect("checked above");
    let with_profile = detect_with(
        &HostSystem::with_env([
            ("SystemRoot", system_root.as_str()),
            ("USERPROFILE", user_profile.as_str()),
        ]),
        HostOs::current(),
    );
    let pwsh = with_profile
        .profiles
        .iter()
        .find(|profile| profile.id == "host:pwsh")
        .expect("pwsh is found through the explicit USERPROFILE");
    assert!(same_path(&pwsh.launch.program, &dotnet_pwsh), "{:?}", pwsh.launch.program);
    assert_eq!(with_profile.default_id.as_deref(), Some("host:pwsh"));
}

#[test]
fn detect_returns_within_the_budget() {
    // The machine is shared with other builds, so one slow sample proves nothing about the
    // code: the fastest of five is compared with the budget, and all five are printed. A
    // blocked call (the failure this guards against) makes every sample slow.
    let samples: Vec<Duration> = (0..5)
        .map(|_| {
            let started = Instant::now();
            let detection = detect();
            let elapsed = started.elapsed();
            assert!(!detection.profiles.is_empty());
            elapsed
        })
        .collect();
    println!("detect() took {samples:?}");
    let fastest = samples.iter().min().copied().unwrap_or(Duration::MAX);
    assert!(fastest < BUDGET, "detect() took {samples:?}; the budget is {BUDGET:?}");
}
