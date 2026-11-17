//! `cargo xtask vt`: build the pinned libghostty-vt static library (spec §5.7, §13.5).
//!
//! The task downloads the pinned Zig toolchain and the pinned libghostty-vt source and
//! dependency tarballs into the developer cache, checks every file against the SHA-256 in
//! `crates/console-terminal/vt_pin.rs` before it is used, builds the library with
//! `zig build --system <deps>` (so Zig fetches nothing), and installs it with a stamp:
//!
//! ```text
//! <cache>/vt/dl/                         verified downloads (the Zig archive is removed after extraction)
//! <cache>/vt/zig-0.17.1-<os>-<arch>/     the Zig toolchain
//! <cache>/vt/src/, <cache>/vt/deps/      the extracted source and Zig packages
//! <cache>/vt/ghostty-vt-1.0.1-<target>/  lib/, include/ghostty/, console-vt.stamp
//! ```
//!
//! `<cache>` is `CONSOLE_DEV_CACHE`, else `%LOCALAPPDATA%\console-dev`, else
//! `$XDG_CACHE_HOME/console-dev`, else `$HOME/.cache/console-dev`. Nothing is written into
//! the repository or a cargo target directory. `cargo build` links what this task installed
//! and never downloads anything.
//!
//! A builder of `cargo xtask remote run` that serves one run starts with an empty cache, so the
//! library must be built in the run that uses it. For that the task runs cargo commands after
//! the build (`--then`), and the Spike V measurements (`--bench`, `--profile-sgr`):
//!
//! ```text
//! cargo xtask vt --target aarch64-unknown-linux-gnu --target x86_64-unknown-linux-gnu \
//!     --then "nextest run -p console-terminal --features ghostty" --bench --profile-sgr
//! ```

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, bail, ensure};
use sha2::{Digest, Sha256};

// The pin is shared with the build script of console-terminal, which uses the parts this task
// does not (the link name, the override variable).
#[allow(dead_code, reason = "items used only by the console-terminal build script")]
#[path = "../../crates/console-terminal/vt_pin.rs"]
mod pin;

pub(crate) use pin::ZIG_VERSION;

/// Arguments for `cargo xtask vt`.
#[derive(clap::Args)]
pub struct Args {
    /// Rust target triple to build the library for; repeat it for several. Default: the
    /// host's (MSVC on Windows, glibc on Linux).
    #[arg(long)]
    target: Vec<String>,
    /// Print only the directory of the installed library on stdout (for scripts).
    #[arg(long)]
    print_dir: bool,
    /// Fetch and verify the pinned Zig toolchain only.
    #[arg(long)]
    zig_only: bool,
    /// After the library is built, run `cargo` with these arguments: one string, split at
    /// whitespace. Repeat it for several commands; they run in order, each even when an earlier
    /// one failed, and the task fails if any failed.
    #[arg(long, value_name = "CARGO ARGS", allow_hyphen_values = true)]
    then: Vec<String>,
    /// After the `--then` commands, run `vt_bench` with the inputs and profiles of
    /// `docs/progress/spikes/V.md`: the dev profile once (16), the optimized-package profile
    /// twice (32).
    #[arg(long)]
    bench: bool,
    /// Linux, last: profile `vt_bench`'s SGR-heavy input on libghostty-vt in the
    /// optimized-package profile and print where the time goes, with `perf` when the kernel
    /// lets this user sample (`perf_event_paranoid` at most 2), else with Valgrind's callgrind.
    /// The tool's packages are fetched from the system's apt sources into a working directory
    /// of the cache and unpacked there, without root rights.
    #[arg(long)]
    profile_sgr: bool,
    /// Linux, last: run the `console-terminal` unit tests these filters select (feature
    /// `ghostty`, filters separated by spaces) under Valgrind's memcheck with libghostty-vt's own
    /// suppressions, once as they are and once with the resize changes of the Linux round
    /// turned off (`CONSOLE_VT_TEST_ROUND4_RESIZE`). Valgrind comes from the system's apt
    /// sources, as for `--profile-sgr`.
    #[arg(long, value_name = "TEST FILTERS")]
    memcheck: Option<String>,
}

/// Runs `cargo xtask vt`.
pub fn run(args: Args) -> anyhow::Result<()> {
    let root = cache_root()?;
    let targets = if args.target.is_empty() { vec![host_target()?] } else { args.target };
    for target in &targets {
        pin::zig_target(target)
            .with_context(|| format!("libghostty-vt has no pinned build for target {target}"))?;
    }
    let zig = ensure_zig(&root)?;
    if args.zig_only {
        println!("Zig {} verified: {}", pin::ZIG_VERSION, zig.display());
        return Ok(());
    }
    for target in &targets {
        build_target(&root, &zig, target, args.print_dir)?;
    }

    // Everything below runs to its end, so that one failure does not hide the other results.
    let mut failed = Vec::new();
    for then in &args.then {
        let mut command = cargo();
        command.args(then.split_whitespace());
        step(&mut failed, &format!("cargo {then}"), command);
    }
    if args.bench {
        for (label, optimized, megabytes) in [
            ("vt_bench, dev profile", false, "16"),
            ("vt_bench, optimized package, run 1", true, "32"),
            ("vt_bench, optimized package, run 2", true, "32"),
        ] {
            step(&mut failed, label, vt_bench(optimized, "run", &["--", megabytes]));
        }
    }
    if args.profile_sgr {
        eprintln!("vt: == profile of the SGR-heavy input");
        if let Err(error) = profile_sgr(&root) {
            eprintln!("vt: profile of the SGR-heavy input: FAILED: {error:#}");
            failed.push("profile of the SGR-heavy input".to_owned());
        }
    }
    if let Some(filters) = &args.memcheck {
        eprintln!("vt: == memcheck: {filters}");
        if let Err(error) = memcheck(&root, filters) {
            eprintln!("vt: memcheck: FAILED: {error:#}");
            failed.push("memcheck".to_owned());
        }
    }
    ensure!(failed.is_empty(), "failed: {}", failed.join("; "));
    Ok(())
}

/// The environment variable that turns off the Linux round's resize changes in
/// `console-terminal`'s tests (`ghostty::ROUND4_RESIZE`).
const ROUND4_RESIZE: &str = "CONSOLE_VT_TEST_ROUND4_RESIZE";

/// Runs the selected `console-terminal` unit tests under memcheck (see `Args::memcheck`).
fn memcheck(root: &Path, filters: &str) -> anyhow::Result<()> {
    ensure!(cfg!(target_os = "linux"), "--memcheck runs on Linux only");
    let out = cargo()
        .args(["test", "-p", "console-terminal", "--features", "ghostty", "--lib", "--no-run"])
        .output()
        .context("cannot run cargo")?;
    let messages = String::from_utf8_lossy(&out.stderr);
    eprint!("{messages}");
    ensure!(out.status.success(), "building the tests failed ({})", out.status);
    let exe = messages
        .lines()
        .filter_map(|line| line.split_once("Executable unittests src/lib.rs ("))
        .find_map(|(_, rest)| rest.strip_suffix(')'))
        .map(|path| workspace_root().join(path))
        .context("cargo did not name the test executable")?;

    let work = Staging(pin::vt_root(root).join(format!("memcheck-{}", std::process::id())));
    let _ = fs::remove_dir_all(&work.0);
    fs::create_dir_all(&work.0).with_context(|| format!("cannot create {}", work.0.display()))?;
    let unpacked = unpack_packages(&work.0, &["valgrind"])?;
    let suppressions = pin::vt_root(root).join("src").join(pin::SOURCE.root).join("valgrind.supp");
    let mut clean = true;
    for (label, round4) in [("as built", false), ("with the round-4 resize behaviour", true)] {
        eprintln!("vt: == memcheck, {label}");
        let mut valgrind = Command::new(unpacked.join("usr").join("bin").join("valgrind"));
        valgrind.env("VALGRIND_LIB", unpacked.join("usr").join("libexec").join("valgrind"));
        valgrind.args([
            "--tool=memcheck",
            "--error-exitcode=99",
            "--leak-check=no",
            "--track-origins=yes",
            "--num-callers=40",
        ]);
        if suppressions.is_file() {
            valgrind.arg(format!("--suppressions={}", suppressions.display()));
        }
        // memcheck needs the dynamic linker's symbols, which only glibc's debug information
        // (the unpacked libc6-dbg) carries.
        let debug = unpacked.join("usr").join("lib").join("debug");
        if debug.is_dir() {
            valgrind.arg(format!("--extra-debuginfo-path={}", debug.display()));
        }
        valgrind.arg(&exe).args(filters.split_whitespace());
        valgrind.args(["--test-threads=1", "--nocapture"]);
        if round4 {
            valgrind.env(ROUND4_RESIZE, "1");
        } else {
            valgrind.env_remove(ROUND4_RESIZE);
        }
        let status = valgrind.status().context("cannot run valgrind")?;
        eprintln!("vt: memcheck, {label}: {status}");
        clean &= status.success();
    }
    ensure!(clean, "memcheck reported errors or a test failed (see above)");
    Ok(())
}

/// Builds the library for `target` unless the pinned build is installed already.
fn build_target(root: &Path, zig: &Path, target: &str, print_dir: bool) -> anyhow::Result<()> {
    let zig_target = pin::zig_target(target)
        .with_context(|| format!("libghostty-vt has no pinned build for target {target}"))?;
    let lib_dir = pin::lib_dir(root, target);
    if installed(&lib_dir, target) {
        if print_dir {
            println!("{}", lib_dir.display());
        } else {
            println!(
                "libghostty-vt {} for {target} already built: {}",
                pin::GHOSTTY_VERSION,
                lib_dir.display()
            );
        }
        return Ok(());
    }

    let started = Instant::now();
    let vt = pin::vt_root(root);
    let source = ensure_extracted(&vt, &pin::SOURCE, "src")?;
    let deps = ensure_extracted(&vt, &pin::DEPS, "deps")?;
    let fetched = started.elapsed();
    let build_started = Instant::now();
    build(zig, &source, &deps, &vt, target, zig_target, &lib_dir)?;
    let built = build_started.elapsed();

    if print_dir {
        println!("{}", lib_dir.display());
    } else {
        println!(
            "libghostty-vt {} for {target} built in {:.1} s (downloads and extraction {:.1} s): {}",
            pin::GHOSTTY_VERSION,
            built.as_secs_f64(),
            fetched.as_secs_f64(),
            lib_dir.display()
        );
    }
    Ok(())
}

/// The workspace root (this crate's parent directory).
fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}

/// The cargo that runs this task (`CARGO`), in the workspace root.
fn cargo() -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(workspace_root());
    command
}

/// Runs one step, prints its outcome and time, and records it in `failed` if it failed.
fn step(failed: &mut Vec<String>, label: &str, mut command: Command) {
    eprintln!("vt: == {label}");
    let started = Instant::now();
    let seconds = || started.elapsed().as_secs_f64();
    match command.status() {
        Ok(status) if status.success() => eprintln!("vt: {label}: ok ({:.1} s)", seconds()),
        Ok(status) => {
            eprintln!("vt: {label}: FAILED ({status}, {:.1} s)", seconds());
            failed.push(label.to_owned());
        }
        Err(error) => {
            eprintln!("vt: {label}: FAILED to start: {error}");
            failed.push(label.to_owned());
        }
    }
}

/// The optimized-package profile of the measurements in `docs/progress/spikes/V.md`: the dev
/// profile with `console-terminal` and every dependency at opt-level 3, debug assertions and
/// overflow checks off for `console-terminal` (not `--release`).
const OPTIMIZED_PACKAGE: [&str; 4] = [
    "profile.dev.package.console-terminal.opt-level=3",
    "profile.dev.package.console-terminal.debug-assertions=false",
    "profile.dev.package.console-terminal.overflow-checks=false",
    "profile.dev.package.\"*\".opt-level=3",
];

/// `cargo <verb>` of the `vt_bench` example with both libraries, then `rest`.
fn vt_bench(optimized: bool, verb: &str, rest: &[&str]) -> Command {
    let mut command = cargo();
    if optimized {
        for config in OPTIMIZED_PACKAGE {
            command.args(["--config", config]);
        }
    }
    command.args([
        verb,
        "-p",
        "console-terminal",
        "--features",
        "ghostty",
        "--example",
        "vt_bench",
    ]);
    command.args(rest);
    command
}

/// Profiles `vt_bench`'s SGR-heavy input on libghostty-vt (see `Args::profile_sgr`).
fn profile_sgr(root: &Path) -> anyhow::Result<()> {
    ensure!(cfg!(target_os = "linux"), "--profile-sgr runs on Linux only");
    let status = vt_bench(true, "build", &[]).status().context("cannot run cargo")?;
    ensure!(status.success(), "building vt_bench failed ({status})");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| workspace_root().join("target"), PathBuf::from);
    let exe = target_dir.join("debug").join("examples").join("vt_bench");
    ensure!(exe.is_file(), "{} was not built", exe.display());

    let work = Staging(pin::vt_root(root).join(format!("profile-{}", std::process::id())));
    let _ = fs::remove_dir_all(&work.0);
    fs::create_dir_all(&work.0).with_context(|| format!("cannot create {}", work.0.display()))?;
    let kernel = output(Command::new("uname").arg("-r"))?.trim().to_owned();
    let paranoid = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned());
    eprintln!("vt: kernel {kernel}, kernel.perf_event_paranoid {paranoid}");
    if paranoid.parse::<i32>().is_ok_and(|level| level <= 2) {
        match perf_profile(&work.0, &kernel, &exe) {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("vt: perf failed ({error:#}); using callgrind"),
        }
    } else {
        eprintln!(
            "vt: perf_event_paranoid {paranoid}: the kernel does not let this user sample with \
             perf; using callgrind"
        );
    }
    callgrind_profile(&work.0, &exe)
}

/// Samples `vt_bench <32 MiB> sgr <5 rounds>` with `perf` and prints the flat profile.
fn perf_profile(work: &Path, kernel: &str, exe: &Path) -> anyhow::Result<()> {
    let unpacked = unpack_packages(work, &[&format!("linux-tools-{kernel}")])?;
    let perf = find_file(&unpacked, &|path| {
        path.file_name().is_some_and(|name| name == "perf")
            && path.parent().is_some_and(|dir| dir.to_string_lossy().contains("tools"))
    })
    .context("the packages hold no perf binary")?;
    let libraries = library_path(&unpacked);
    let data = work.join("perf.data");
    let mut record = Command::new(&perf);
    record.env("LD_LIBRARY_PATH", &libraries).args(["record", "-F", "1999", "-o"]);
    record.arg(&data).arg("--").arg(exe).args(["32", "sgr", "5"]);
    let status = record.status().context("cannot run perf")?;
    ensure!(status.success(), "perf record failed ({status})");
    for sort in ["dso", "dso,sym"] {
        eprintln!("vt: == perf report --sort {sort}");
        let mut report = Command::new(&perf);
        report.env("LD_LIBRARY_PATH", &libraries).args(["report", "--stdio", "--no-children"]);
        report.args(["--sort", sort, "--percent-limit", "0.5", "-i"]).arg(&data);
        let status = report.status().context("cannot run perf report")?;
        ensure!(status.success(), "perf report failed ({status})");
    }
    Ok(())
}

/// Runs `vt_bench <4 MiB> sgr <1 round>` under callgrind and prints the cost by function.
fn callgrind_profile(work: &Path, exe: &Path) -> anyhow::Result<()> {
    let unpacked = unpack_packages(work, &["valgrind"])?;
    let bin = unpacked.join("usr").join("bin");
    let data = work.join("callgrind.out");
    let mut callgrind = Command::new(bin.join("valgrind"));
    callgrind.env("VALGRIND_LIB", unpacked.join("usr").join("libexec").join("valgrind"));
    callgrind.arg("--tool=callgrind").arg(format!("--callgrind-out-file={}", data.display()));
    // Only what vt_bench times: feeding and taking the output, not making the input.
    callgrind.arg("--toggle-collect=vt_bench::throughput*");
    callgrind.arg(exe).args(["4", "sgr", "1"]);
    let status = callgrind.status().context("cannot run valgrind")?;
    ensure!(status.success(), "callgrind failed ({status})");
    // Exclusive cost per function; inclusive costs are not printed, because inlined code and
    // recursion through the library's callbacks form cycles that make them meaningless.
    eprintln!("vt: == callgrind_annotate (exclusive)");
    let mut annotate = Command::new(bin.join("callgrind_annotate"));
    annotate.args(["--inclusive=no", "--threshold=99", "--auto=no"]).arg(&data);
    let status = annotate.status().context("cannot run callgrind_annotate")?;
    ensure!(status.success(), "callgrind_annotate failed ({status})");
    Ok(())
}

/// Fetches `packages` and the packages they need that are not installed, from the system's apt
/// sources, without root rights (apt's state and cache live in `work`), and unpacks them into
/// `<work>/root`, which it returns. Nothing is installed.
fn unpack_packages(work: &Path, packages: &[&str]) -> anyhow::Result<PathBuf> {
    let apt = work.join("apt");
    for dir in ["state/lists/partial", "cache/archives/partial"] {
        fs::create_dir_all(apt.join(dir))?;
    }
    let with_options = |program: &str| {
        let mut command = Command::new(program);
        for (key, value) in [
            ("Dir::State", apt.join("state")),
            ("Dir::State::status", PathBuf::from("/var/lib/dpkg/status")),
            ("Dir::Cache", apt.join("cache")),
        ] {
            command.arg("-o").arg(format!("{key}={}", value.display()));
        }
        command.args(["-o", "Debug::NoLocking=1", "-q"]);
        command
    };
    let mut update = with_options("apt-get");
    update.arg("update");
    let status = update.status().context("cannot run apt-get")?;
    ensure!(status.success(), "apt-get update failed ({status})");

    let mut depends = with_options("apt-cache");
    depends.args(["depends", "--recurse", "--no-recommends", "--no-suggests"]);
    depends.args(["--no-conflicts", "--no-breaks", "--no-replaces", "--no-enhances"]);
    depends.args(packages);
    let listing = output(&mut depends)?;
    let names: BTreeSet<&str> =
        listing.lines().filter(|line| !line.is_empty() && !line.starts_with([' ', '<'])).collect();
    let missing: Vec<&str> = names.into_iter().filter(|name| !installed_package(name)).collect();
    eprintln!("vt: fetching {} package(s): {}", missing.len(), missing.join(" "));
    let debs = work.join("debs");
    fs::create_dir_all(&debs)?;
    let mut download = with_options("apt-get");
    download.arg("download").args(&missing).current_dir(&debs);
    let status = download.status().context("cannot run apt-get download")?;
    ensure!(status.success(), "apt-get download failed ({status})");

    let unpacked = work.join("root");
    fs::create_dir_all(&unpacked)?;
    for entry in fs::read_dir(&debs)? {
        let deb = entry?.path();
        if deb.extension().is_some_and(|extension| extension == "deb") {
            let status = Command::new("dpkg-deb")
                .arg("-x")
                .arg(&deb)
                .arg(&unpacked)
                .status()
                .context("cannot run dpkg-deb")?;
            ensure!(status.success(), "unpacking {} failed ({status})", deb.display());
        }
    }
    Ok(unpacked)
}

/// Whether dpkg has `name` installed.
fn installed_package(name: &str) -> bool {
    Command::new("dpkg-query")
        .args(["-W", "-f=${db:Status-Status}", name])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout == b"installed")
}

/// The library directories of an unpacked package tree, for `LD_LIBRARY_PATH`.
fn library_path(unpacked: &Path) -> String {
    let triple = format!("{}-linux-gnu", std::env::consts::ARCH);
    [
        unpacked.join("usr").join("lib").join(&triple),
        unpacked.join("lib").join(&triple),
        unpacked.join("usr").join("lib"),
    ]
    .iter()
    .map(|dir| dir.display().to_string())
    .collect::<Vec<_>>()
    .join(":")
}

/// The first regular file below `dir` that `wanted` accepts (symbolic links are not followed).
fn find_file(dir: &Path, wanted: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(dir).ok()?.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type().ok()?;
        if kind.is_file() && wanted(&path) {
            return Some(path);
        }
        if kind.is_dir()
            && let Some(found) = find_file(&path, wanted)
        {
            return Some(found);
        }
    }
    None
}

/// Runs `command` and returns its standard output; fails if it fails.
fn output(command: &mut Command) -> anyhow::Result<String> {
    let out = command.output().with_context(|| format!("cannot run {command:?}"))?;
    ensure!(
        out.status.success(),
        "{command:?} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the pinned Zig toolchain is installed, and where its executable is.
pub(crate) fn zig_status() -> anyhow::Result<Option<PathBuf>> {
    let root = cache_root()?;
    let download = host_zig()?;
    let (dir, exe) = zig_paths(&root, &download);
    Ok(stamped(&dir, download.sha256).then_some(exe))
}

/// Installs the pinned Zig toolchain if it is missing and returns its executable.
pub(crate) fn install_zig() -> anyhow::Result<PathBuf> {
    ensure_zig(&cache_root()?)
}

fn cache_root() -> anyhow::Result<PathBuf> {
    pin::cache_root(|name| std::env::var(name).ok()).with_context(|| {
        format!("none of {} is set; cannot place the developer cache", pin::CACHE_ENV.join(", "))
    })
}

/// The Rust target triple of the host, as the workspace builds it.
fn host_target() -> anyhow::Result<String> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    Ok(match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "linux" => format!("{arch}-unknown-linux-gnu"),
        "macos" => format!("{arch}-apple-darwin"),
        _ => bail!("no libghostty-vt build for host {os}/{arch}"),
    })
}

fn host_zig() -> anyhow::Result<pin::Download> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    pin::zig_for(os, arch).with_context(|| format!("no pinned Zig for host {os}/{arch}"))
}

/// The directory the Zig archive is extracted into, and the executable inside it.
fn zig_paths(root: &Path, download: &pin::Download) -> (PathBuf, PathBuf) {
    let dir = pin::vt_root(root).join(format!(
        "zig-{}-{}-{}",
        pin::ZIG_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let exe = dir.join(download.root).join(format!("zig{}", std::env::consts::EXE_SUFFIX));
    (dir, exe)
}

fn ensure_zig(root: &Path) -> anyhow::Result<PathBuf> {
    let download = host_zig()?;
    let (dir, exe) = zig_paths(root, &download);
    if !stamped(&dir, download.sha256) {
        let archive = fetch(&pin::vt_root(root), &download)?;
        extract_into(&archive, &dir, download.sha256)?;
        // The extracted tree is what is used from now on; the 100 MB archive is not kept.
        let _ = fs::remove_file(&archive);
    }
    ensure!(exe.is_file(), "the Zig archive did not contain {}", exe.display());
    Ok(exe)
}

/// Extracts a verified download below `<vt>/<name>/` unless it is there already, and returns
/// the archive's top-level directory.
fn ensure_extracted(vt: &Path, download: &pin::Download, name: &str) -> anyhow::Result<PathBuf> {
    let dir = vt.join(name);
    if !stamped(&dir, download.sha256) {
        let archive = fetch(vt, download)?;
        extract_into(&archive, &dir, download.sha256)?;
    }
    let top = dir.join(download.root);
    ensure!(top.is_dir(), "{} did not contain {}", download.file, download.root);
    Ok(top)
}

/// Name of the file that marks an extracted directory as complete; it holds the archive's
/// SHA-256.
const EXTRACTED_STAMP: &str = ".console-extracted";

fn stamped(dir: &Path, sha256: &str) -> bool {
    fs::read_to_string(dir.join(EXTRACTED_STAMP)).is_ok_and(|text| text.trim() == sha256)
}

/// Returns the verified download in `<vt>/dl/`, downloading it if it is missing or wrong.
fn fetch(vt: &Path, download: &pin::Download) -> anyhow::Result<PathBuf> {
    let dl = vt.join("dl");
    fs::create_dir_all(&dl).with_context(|| format!("cannot create {}", dl.display()))?;
    let path = dl.join(download.file);
    if path.is_file() && sha256_file(&path)? == download.sha256 {
        return Ok(path);
    }
    let partial = dl.join(format!("{}.partial-{}", download.file, std::process::id()));
    eprintln!("vt: downloading {}", download.url);
    let started = Instant::now();
    let result = curl(download.url, &partial).and_then(|()| {
        verify_sha256(&partial, download.sha256)
            .with_context(|| format!("{} is not the pinned file", download.url))
    });
    if let Err(error) = result {
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    fs::rename(&partial, &path).with_context(|| format!("cannot move to {}", path.display()))?;
    eprintln!("vt: verified {} ({:.1} s)", download.file, started.elapsed().as_secs_f64());
    Ok(path)
}

/// Extracts `archive` (verified again first) into `dir` through a staging directory, then
/// stamps it. A half-extracted tree is never stamped, so an interrupted run starts over.
fn extract_into(archive: &Path, dir: &Path, sha256: &str) -> anyhow::Result<()> {
    verify_sha256(archive, sha256)?;
    let parent = dir.parent().context("the extraction directory has no parent")?;
    let staging = Staging(parent.join(format!(".staging-{}", std::process::id())));
    let _ = fs::remove_dir_all(&staging.0);
    fs::create_dir_all(&staging.0)
        .with_context(|| format!("cannot create {}", staging.0.display()))?;
    let started = Instant::now();
    let status = Command::new(tar()?)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&staging.0)
        .status()
        .context("cannot run tar")?;
    ensure!(status.success(), "extracting {} failed ({status})", archive.display());
    fs::write(staging.0.join(EXTRACTED_STAMP), sha256)?;
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    }
    fs::rename(&staging.0, dir).with_context(|| format!("cannot move to {}", dir.display()))?;
    eprintln!(
        "vt: extracted {} ({:.1} s)",
        archive.file_name().unwrap_or_default().to_string_lossy(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Whether `lib_dir` holds a library built from the pinned inputs for `target`.
fn installed(lib_dir: &Path, target: &str) -> bool {
    fs::read_to_string(lib_dir.join(pin::STAMP_FILE)).is_ok_and(|s| s == pin::stamp_text(target))
        && lib_dir.join("lib").join(pin::static_lib_file(target)).is_file()
        && lib_dir.join("include").join("ghostty").join("vt.h").is_file()
}

/// Runs `zig build` for `target` and installs the result in `lib_dir`.
fn build(
    zig: &Path,
    source: &Path,
    deps: &Path,
    vt: &Path,
    target: &str,
    zig_target: &str,
    lib_dir: &Path,
) -> anyhow::Result<()> {
    let work = Staging(vt.join(format!("build-{target}-{}", std::process::id())));
    let _ = fs::remove_dir_all(&work.0);
    let prefix = work.0.join("out");
    let read = |file: &str| fs::read_to_string(source.join(file)).map(|v| v.trim().to_owned());
    let version = read("VERSION").unwrap_or_else(|_| pin::GHOSTTY_VERSION.to_owned());

    let mut command = Command::new(zig);
    command
        .arg("build")
        .arg("-Demit-lib-vt")
        .arg("-Doptimize=ReleaseFast")
        .arg("-Dsimd=true")
        .arg(format!("-Dtarget={zig_target}"))
        .arg("-Dcpu=baseline")
        .arg(format!("-Dversion-string={version}"))
        .arg("-Demit-xcframework=false")
        .arg("-Demit-themes=false")
        .arg("--prefix")
        .arg(&prefix)
        .arg("--cache-dir")
        .arg(work.0.join("cache"))
        // Packages come from the verified deps tarball only; Zig fetches nothing.
        .arg("--system")
        .arg(deps)
        .env("ZIG_GLOBAL_CACHE_DIR", work.0.join("global"))
        .env("ZIG_LOCAL_CACHE_DIR", work.0.join("cache"))
        .current_dir(source);
    if let Ok(lib_version) = read("LIB_VERSION") {
        command.arg(format!("-Dlib-version-string={lib_version}"));
    }
    // Zig uses every core by default; under the build-slot wrapper it gets the slot's share.
    if let Some(jobs) = std::env::var("CARGO_BUILD_JOBS").ok().filter(|j| j.parse::<u16>().is_ok())
    {
        command.arg(format!("-j{jobs}"));
    }
    eprintln!("vt: zig build for {zig_target} in {}", source.display());
    let status = command.status().context("cannot run zig")?;
    ensure!(status.success(), "zig build failed ({status})");

    let lib = prefix.join("lib").join(pin::static_lib_file(target));
    ensure!(lib.is_file(), "zig build did not produce {}", lib.display());
    ensure!(
        prefix.join("include").join("ghostty").join("vt.h").is_file(),
        "zig build did not install the headers"
    );
    fs::write(prefix.join(pin::STAMP_FILE), pin::stamp_text(target))?;
    if lib_dir.exists() {
        fs::remove_dir_all(lib_dir)
            .with_context(|| format!("cannot remove {}", lib_dir.display()))?;
    }
    fs::rename(&prefix, lib_dir)
        .with_context(|| format!("cannot move to {}", lib_dir.display()))?;
    ensure!(installed(lib_dir, target), "the installed library failed verification");
    Ok(())
}

/// Removes a working directory when the task ends, however it ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Lowercase hex SHA-256 of a file.
fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn verify_sha256(path: &Path, expected: &str) -> anyhow::Result<()> {
    let actual = sha256_file(path)?;
    ensure!(
        actual == expected,
        "SHA-256 mismatch for {}: expected {expected}, found {actual}",
        path.display()
    );
    Ok(())
}

/// `tar`: on Windows the bsdtar in System32 (it reads zip and tar.gz), addressed by absolute
/// path so that `PATH` (where Git puts a GNU tar) plays no part; elsewhere `tar` on `PATH`.
fn tar() -> anyhow::Result<PathBuf> {
    system_tool("tar")
}

fn system_tool(name: &str) -> anyhow::Result<PathBuf> {
    if std::env::consts::OS != "windows" {
        return Ok(PathBuf::from(name));
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let tool = PathBuf::from(system_root).join("System32").join(format!("{name}.exe"));
    ensure!(tool.is_file(), "{} not found", tool.display());
    Ok(tool)
}

fn curl(url: &str, dest: &Path) -> anyhow::Result<()> {
    ensure!(url.starts_with("https://"), "refusing to download over anything but https: {url}");
    let status = Command::new(system_tool("curl")?)
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"])
        .args(["--connect-timeout", "30", "--max-time", "900", "--retry", "2"])
        .arg("--output")
        .arg(dest)
        .arg(url)
        .status()
        .context("cannot run curl")?;
    ensure!(status.success(), "download failed ({status}): {url}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_sha256_hex(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn every_pinned_download_is_https_with_a_sha256() {
        let zig = pin::ZIG.iter().map(|(_, _, download)| *download);
        for download in [pin::SOURCE, pin::DEPS].into_iter().chain(zig) {
            assert!(download.url.starts_with("https://"), "{download:?}");
            assert!(download.url.ends_with(download.file), "{download:?}");
            assert!(is_sha256_hex(download.sha256), "{download:?}");
            assert!(download.file.contains(download.root), "{download:?}");
        }
        assert!(pin::SOURCE.url.contains(pin::GHOSTTY_VERSION));
        for (_, _, download) in pin::ZIG {
            assert!(download.url.contains(pin::ZIG_VERSION), "{download:?}");
        }
    }

    #[test]
    fn the_spec_targets_have_a_zig_target_and_a_library_name() {
        for (target, lib) in [
            ("x86_64-pc-windows-msvc", "ghostty-vt-static.lib"),
            ("aarch64-pc-windows-msvc", "ghostty-vt-static.lib"),
            ("x86_64-unknown-linux-gnu", "libghostty-vt.a"),
            ("aarch64-unknown-linux-gnu", "libghostty-vt.a"),
            ("aarch64-apple-darwin", "libghostty-vt.a"),
            ("x86_64-apple-darwin", "libghostty-vt.a"),
        ] {
            assert!(pin::zig_target(target).is_some(), "{target}");
            assert_eq!(pin::static_lib_file(target), lib);
        }
        assert_eq!(pin::zig_target("riscv64gc-unknown-linux-gnu"), None);
    }

    #[test]
    fn the_cache_root_follows_the_variables_in_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
            }
        };
        let root = |pairs| pin::cache_root(env(pairs));
        assert_eq!(root(&[("CONSOLE_DEV_CACHE", "/c"), ("HOME", "/h")]), Some("/c".into()));
        assert_eq!(
            root(&[("CONSOLE_DEV_CACHE", ""), ("LOCALAPPDATA", "L")]),
            Some(Path::new("L").join("console-dev"))
        );
        assert_eq!(root(&[("XDG_CACHE_HOME", "/x")]), Some(Path::new("/x").join("console-dev")));
        assert_eq!(
            root(&[("HOME", "/h")]),
            Some(Path::new("/h").join(".cache").join("console-dev"))
        );
        assert_eq!(root(&[]), None);
    }

    #[test]
    fn a_library_without_the_exact_stamp_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        fs::create_dir_all(dir.path().join("lib")).unwrap();
        fs::create_dir_all(dir.path().join("include/ghostty")).unwrap();
        fs::write(dir.path().join("lib/libghostty-vt.a"), b"!<arch>\n").unwrap();
        fs::write(dir.path().join("include/ghostty/vt.h"), b"").unwrap();
        assert!(!installed(dir.path(), target), "no stamp");
        fs::write(dir.path().join(pin::STAMP_FILE), pin::stamp_text("aarch64-apple-darwin"))
            .unwrap();
        assert!(!installed(dir.path(), target), "stamp of another target");
        fs::write(dir.path().join(pin::STAMP_FILE), pin::stamp_text(target)).unwrap();
        assert!(installed(dir.path(), target));
    }

    #[test]
    fn an_extracted_tree_counts_only_with_the_matching_stamp() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!stamped(dir.path(), pin::SOURCE.sha256));
        fs::write(dir.path().join(EXTRACTED_STAMP), pin::DEPS.sha256).unwrap();
        assert!(!stamped(dir.path(), pin::SOURCE.sha256));
        fs::write(dir.path().join(EXTRACTED_STAMP), pin::SOURCE.sha256).unwrap();
        assert!(stamped(dir.path(), pin::SOURCE.sha256));
    }

    #[test]
    fn a_wrong_archive_is_refused_before_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("x.tar.gz");
        fs::write(&archive, b"not the pinned archive").unwrap();
        let target = dir.path().join("out");
        let error = extract_into(&archive, &target, pin::SOURCE.sha256).unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        assert!(!target.exists());
    }

    #[test]
    fn then_commands_keep_their_hyphens_and_targets_repeat() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }
        let cli = <Cli as clap::Parser>::try_parse_from([
            "vt",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--then",
            "clippy -p console-terminal -- -D warnings",
            "--then",
            "--version",
            "--bench",
        ])
        .unwrap();
        assert_eq!(cli.args.target, ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"]);
        assert_eq!(cli.args.then, ["clippy -p console-terminal -- -D warnings", "--version"]);
        assert!(cli.args.bench && !cli.args.profile_sgr && cli.args.memcheck.is_none());
        let words: Vec<&str> = cli.args.then[0].split_whitespace().collect();
        assert_eq!(words, ["clippy", "-p", "console-terminal", "--", "-D", "warnings"]);
        let cli =
            <Cli as clap::Parser>::try_parse_from(["vt", "--memcheck", "round_trip x::y"]).unwrap();
        assert_eq!(cli.args.memcheck.as_deref(), Some("round_trip x::y"));
    }

    #[test]
    fn the_benchmark_profile_is_the_one_of_the_measurements() {
        let command = vt_bench(true, "run", &["--", "32"]);
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert_eq!(args.iter().filter(|arg| *arg == "--config").count(), 4);
        assert!(args.contains(&"profile.dev.package.\"*\".opt-level=3".to_owned()));
        assert!(!args.iter().any(|arg| arg == "--release"));
        assert_eq!(args[args.len() - 2..], ["--", "32"]);
    }

    #[test]
    fn find_file_walks_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("usr/lib/linux-aws-tools-6.8.0-1/");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(dir.path().join("usr/bin")).unwrap();
        fs::write(dir.path().join("usr/bin/perf"), b"wrapper").unwrap();
        fs::write(tools.join("perf"), b"binary").unwrap();
        let found = find_file(dir.path(), &|path| {
            path.file_name().is_some_and(|name| name == "perf")
                && path.parent().is_some_and(|dir| dir.to_string_lossy().contains("tools"))
        });
        assert_eq!(found, Some(tools.join("perf")));
    }

    #[test]
    fn downloads_must_use_https() {
        let dir = tempfile::tempdir().unwrap();
        let error = curl("http://example.invalid/x", &dir.path().join("x")).unwrap_err();
        assert!(error.to_string().contains("https"), "{error}");
    }
}
