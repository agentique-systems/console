//! Brief item 10: where the code and the console host come from (spec §13.2, §5.3).

use std::path::{Path, PathBuf};
use std::time::Duration;

use console_pty::conpty::{ConptyApi, ConptyBuild, ConptyError, ConptySession};
use console_pty::pin;

use crate::common::{
    Process, Which, api, assert_no_hosts, fixture_config, host_children, pinned_dir, same_file,
    spawn_fixture,
};

/// A scratch directory under the target directory that is emptied at the start of each run.
/// (A loaded DLL cannot be deleted while the test process lives, so cleanup happens next time.)
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("conpty-load").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

#[test]
fn pinned_dll_is_loaded_from_the_pinned_directory() {
    let (Some(dir), Some(api)) = (pinned_dir(), api(Which::Pinned)) else { return };
    assert!(
        same_file(api.module_path(), &dir.join(pin::DLL_NAME)),
        "loaded module is {}",
        api.module_path().display()
    );
    assert_eq!(api.host_path(), Some(dir.join(pin::HOST_NAME)));
    assert_eq!(api.build(), &ConptyBuild::Pinned { dir });
}

#[test]
fn pinned_session_runs_the_pinned_console_host() {
    let (Some(dir), Some(api)) = (pinned_dir(), api(Which::Pinned)) else { return };
    assert_no_hosts("no console host before the first session");
    let pty = spawn_fixture(&api, &["idle"]);
    let hosts = host_children();
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    let image = Process::open(hosts[0].0).expect("open the console host").image();
    assert!(
        same_file(&image, &dir.join(pin::HOST_NAME)),
        "the pinned build must run its own OpenConsole.exe, not {}",
        image.display()
    );
    drop(pty);
}

#[test]
fn inbox_session_runs_the_system_console_host() {
    let api = api(Which::Inbox).expect("the in-box build is always available");
    let module = api.module_path().to_string_lossy().to_ascii_lowercase();
    assert!(module.ends_with("\\system32\\kernel32.dll"), "{module}");
    assert_eq!(api.host_path(), None);

    let pty = spawn_fixture(&api, &["idle"]);
    let hosts = host_children();
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    let image = Process::open(hosts[0].0).expect("open the console host").image();
    let image = image.to_string_lossy().to_ascii_lowercase();
    assert!(image.ends_with("\\system32\\conhost.exe"), "{image}");
    drop(pty);
}

#[test]
fn missing_console_host_is_an_error_not_a_silent_fallback() {
    let Some(pinned) = pinned_dir() else { return };
    let dir = scratch("no-host");
    std::fs::copy(pinned.join(pin::DLL_NAME), dir.join(pin::DLL_NAME)).expect("copy conpty.dll");

    let error = ConptyApi::load(&ConptyBuild::Pinned { dir: dir.clone() })
        .expect_err("conpty.dll without OpenConsole.exe must not load");
    assert!(
        matches!(&error, ConptyError::HostMissing(path) if *path == dir.join(pin::HOST_NAME)),
        "{error:?}"
    );
    assert_no_hosts("nothing may have been started");
}

#[test]
fn console_host_removed_after_load_fails_the_spawn() {
    let Some(pinned) = pinned_dir() else { return };
    let dir = scratch("host-removed");
    for name in [pin::DLL_NAME, pin::HOST_NAME] {
        std::fs::copy(pinned.join(name), dir.join(name)).expect("copy the pinned pair");
    }
    let api = ConptyApi::load(&ConptyBuild::Pinned { dir: dir.clone() }).expect("load the copy");
    assert!(same_file(api.module_path(), &dir.join(pin::DLL_NAME)));

    // The library decides which host to start on its first use. If the host has vanished by
    // then, it would pick conhost.exe and keep that choice for the life of the process.
    std::fs::remove_file(dir.join(pin::HOST_NAME)).expect("remove the host");
    let error = ConptySession::spawn(&api, &fixture_config(&["idle"]))
        .expect_err("spawning without the pinned host must fail");
    assert!(matches!(error, ConptyError::HostMissing(_)), "{error:?}");
    assert_no_hosts("no in-box conhost may have been started instead");

    // Once the host is back, the same loaded library uses it.
    std::fs::copy(pinned.join(pin::HOST_NAME), dir.join(pin::HOST_NAME)).expect("restore");
    let (session, reader, input) =
        ConptySession::spawn(&api, &fixture_config(&["idle"])).expect("spawn with the host back");
    let hosts = host_children();
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    let image = Process::open(hosts[0].0).expect("open the console host").image();
    assert!(same_file(&image, &dir.join(pin::HOST_NAME)), "{}", image.display());
    drop((reader, input));
    drop(session);
    assert!(crate::common::wait_for_host_count(0, Duration::from_secs(10)));
}

#[test]
fn missing_dll_is_an_error() {
    let dir = scratch("empty");
    let error = ConptyApi::load(&ConptyBuild::Pinned { dir: dir.clone() }).expect_err("no dll");
    assert!(
        matches!(&error, ConptyError::DllMissing(path) if *path == dir.join(pin::DLL_NAME)),
        "{error:?}"
    );
}

#[test]
fn relative_pinned_directory_is_rejected() {
    // Spec §13.2: never the current directory. A relative path would be resolved against it.
    for dir in ["conpty", ".", "..\\conpty", "\\conpty"] {
        let error = ConptyApi::load(&ConptyBuild::Pinned { dir: PathBuf::from(dir) })
            .expect_err("a relative directory must be rejected");
        assert!(matches!(error, ConptyError::NotAbsolute { .. }), "{dir}: {error:?}");
    }
}

#[test]
fn relative_program_is_rejected() {
    let api = api(Which::Inbox).expect("the in-box build is always available");
    let mut cfg = fixture_config(&["idle"]);
    cfg.program = PathBuf::from("conpty-fixture.exe");
    let error = ConptySession::spawn(&api, &cfg).expect_err("a bare program name must be rejected");
    assert!(matches!(error, ConptyError::NotAbsolute { .. }), "{error:?}");
    assert_no_hosts("nothing may have been started");
}

#[test]
fn invalid_sizes_are_rejected() {
    let api = api(Which::Inbox).expect("the in-box build is always available");
    for (cols, rows) in [(0, 24), (80, 0), (40_000, 24), (80, 40_000)] {
        let mut cfg = fixture_config(&["idle"]);
        (cfg.cols, cfg.rows) = (cols, rows);
        let error = ConptySession::spawn(&api, &cfg).expect_err("invalid size");
        assert!(matches!(error, ConptyError::InvalidSize { .. }), "{cols}x{rows}: {error:?}");
    }
    assert_no_hosts("an invalid size must not start anything");
}

#[test]
fn nonexistent_program_fails_and_leaves_no_console_host() {
    for which in [Which::Pinned, Which::Inbox] {
        let Some(api) = api(which) else { continue };
        let mut cfg = fixture_config(&[]);
        cfg.program = scratch("no-program").join("does-not-exist.exe");
        let error = ConptySession::spawn(&api, &cfg).expect_err("the program does not exist");
        assert!(matches!(error, ConptyError::Os { op: "CreateProcessW", .. }), "{error:?}");
        assert!(
            crate::common::wait_for_host_count(0, Duration::from_secs(10)),
            "{which:?}: the console host of the failed spawn is still running: {:?}",
            host_children()
        );
    }
}
