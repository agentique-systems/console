//! Finding the pinned ConPTY pair for tests, and what happens when it is not installed.
//! Shared by the `conpty` and `contract` test suites (included with `#[path]`).
//!
//! Review follow-up 2 of WP M1-07: a test that needs the pinned build must not pass silently
//! without it. By default it prints `SKIP <test>: <reason>` on standard error (nextest shows
//! it with `--success-output final`, cargo test with `--nocapture`). With
//! `CONSOLE_REQUIRE_PINNED_CONPTY=1` in the environment the test **fails** instead: that is
//! what CI and the definition-of-done run set, so a green run proves the pinned build was
//! exercised.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use console_pty::pin;
use sha2::{Digest, Sha256};

/// Environment variable that turns "skip without the pinned pair" into a failure.
pub const REQUIRE_PINNED: &str = "CONSOLE_REQUIRE_PINNED_CONPTY";

/// Whether the value of [`REQUIRE_PINNED`] asks for the pinned build: exactly `1`.
pub fn required_by(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

fn sha256_file(path: &Path) -> String {
    let bytes =
        std::fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Checks that `dir` holds the pinned pair. `Err` carries the reason for a skip. A pair that
/// is present but is not the pinned one is never a skip: that panics, so that no test can
/// mistake some other build for the pinned one.
pub fn locate(dir: Option<PathBuf>) -> Result<PathBuf, String> {
    let files = pin::for_host().ok_or_else(|| {
        format!("there is no pinned ConPTY build for the {} architecture", std::env::consts::ARCH)
    })?;
    let dir = dir.ok_or(
        "neither CONSOLE_DEV_CACHE nor LOCALAPPDATA is set, so there is no developer cache",
    )?;
    let (dll, host) = (dir.join(pin::DLL_NAME), dir.join(pin::HOST_NAME));
    if !dll.is_file() || !host.is_file() {
        return Err(format!(
            "pinned ConPTY {} is not installed in {}. Run `cargo xtask conpty` (needs the \
             network once), then re-run the tests",
            pin::VERSION,
            dir.display()
        ));
    }
    assert_eq!(sha256_file(&dll), files.dll_sha256, "{} is not the pinned build", dll.display());
    assert_eq!(sha256_file(&host), files.host_sha256, "{} is not the pinned build", host.display());
    Ok(dir)
}

/// Turns the result of [`locate`] into the test's decision: the directory, or `None` after
/// printing a visible skip reason, or a panic (a failed test) when the pinned build is
/// `required`.
pub fn resolve(located: Result<PathBuf, String>, required: bool) -> Option<PathBuf> {
    match located {
        Ok(dir) => Some(dir),
        Err(reason) if required => {
            panic!("{REQUIRE_PINNED}=1 forbids skipping tests of the pinned ConPTY build: {reason}")
        }
        Err(reason) => {
            let thread = std::thread::current();
            let test = thread.name().unwrap_or("<unnamed test>");
            eprintln!("SKIP {test}: {reason}. (Set {REQUIRE_PINNED}=1 to make this a failure.)");
            None
        }
    }
}

/// The directory of the pinned pair that `cargo xtask conpty` installs, verified against the
/// pin; or `None` (after printing why) if it is not installed. Fails the test instead when
/// [`REQUIRE_PINNED`] is `1`.
pub fn pinned_dir() -> Option<PathBuf> {
    // The files are hashed once per process; the decision is taken (and a skip printed) for
    // every test that asks.
    static LOCATED: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let located = LOCATED.get_or_init(|| locate(pin::dev_dir())).clone();
    let required = required_by(std::env::var_os(REQUIRE_PINNED).as_deref());
    resolve(located, required)
}
