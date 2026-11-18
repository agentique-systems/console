//! `cargo xtask bootstrap`: prepares a machine for Console development with one cross-platform
//! command (spec §11.4 "One build entry point", §21 item 2, F-047).
//!
//! User-level only. Bootstrap runs nothing but `git`, `rustc`, `rustup`, and `cargo`; what it
//! installs goes to the rustup home and to `$CARGO_HOME/bin`. It never needs Administrator or
//! root rights and never edits `PATH`. What needs a system installer (the platform's C
//! toolchain, GPUI's Linux packages) is printed, not installed.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

use crate::{hygiene, vt};

/// Arguments for `cargo xtask bootstrap`.
#[derive(clap::Args)]
pub struct Args {
    /// Only report what is present and what is missing; install nothing. Fails when
    /// something is missing.
    #[arg(long)]
    check: bool,
}

/// Cargo subcommands the gate needs (`cargo xtask ci`): `(crate, subcommand)`.
const CARGO_TOOLS: &[(&str, &str)] = &[("cargo-nextest", "nextest"), ("cargo-deny", "deny")];

/// Debian/Ubuntu packages for the platform C toolchain on Linux (spec §11.4).
const LINUX_BUILD_APT: &[&str] = &["build-essential", "pkg-config"];

/// Debian/Ubuntu packages that GPUI's Linux backend needs: ALSA, fontconfig, Wayland, X11,
/// xkbcommon, and the Vulkan loader (taken from the dependency script of the pinned Zed
/// revision, ADR-016). Only the GUI crates need them. The CI workflow installs the same list;
/// a test keeps the two in sync. Not yet proven on a Linux machine (ADR-109: pending CI).
const LINUX_GUI_APT: &[&str] = &[
    "libasound2-dev",
    "libfontconfig-dev",
    "libwayland-dev",
    "libx11-xcb-dev",
    "libxkbcommon-x11-dev",
    "libvulkan1",
];

/// The toolchain that `rust-toolchain.toml` pins (ADR-017).
#[derive(Debug, PartialEq, Eq)]
struct Pin {
    channel: String,
    components: Vec<String>,
    targets: Vec<String>,
}

impl Pin {
    /// Parses the text of `rust-toolchain.toml`.
    fn parse(text: &str) -> anyhow::Result<Self> {
        let file: toml::Table = text.parse().context("rust-toolchain.toml is not valid TOML")?;
        let toolchain = file
            .get("toolchain")
            .and_then(toml::Value::as_table)
            .context("rust-toolchain.toml has no [toolchain] table")?;
        let channel = toolchain
            .get("channel")
            .and_then(toml::Value::as_str)
            .context("rust-toolchain.toml has no `channel`")?
            .to_string();
        let list = |key: &str| -> Vec<String> {
            let values = toolchain.get(key).and_then(toml::Value::as_array);
            values
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect()
        };
        Ok(Self { channel, components: list("components"), targets: list("targets") })
    }
}

/// True when the output of `rustc --version` is the pinned channel. A numeric channel pins a
/// version (`1.97.1`, or `1.97` for any patch release); a named channel pins a release train.
fn rustc_matches(version_output: &str, channel: &str) -> bool {
    let Some(version) = version_output.split_whitespace().nth(1) else { return false };
    if channel.starts_with(|c: char| c.is_ascii_digit()) {
        return version == channel
            || version.strip_prefix(channel).is_some_and(|rest| rest.starts_with('.'));
    }
    match channel.split('-').next() {
        Some("stable") => !version.contains('-'),
        Some(train @ ("beta" | "nightly")) => version.contains(&format!("-{train}")),
        _ => false,
    }
}

/// What bootstrap needs from the machine. Tests use a fake.
trait Host {
    /// Runs a command quietly and returns its standard output, or `None` when the program is
    /// not found or exits with an error.
    fn probe(&mut self, program: &str, args: &[&str]) -> Option<String>;

    /// Runs a command that installs something, with its output shown. True on success.
    fn install(&mut self, program: &str, args: &[&str]) -> bool;

    /// State of the pinned Zig toolchain that builds libghostty-vt (spec §5.7, §13.5); with
    /// `install`, a missing one is downloaded, verified, and extracted into the developer
    /// cache first. It is not a program on `PATH`, so it is checked here and not with `probe`.
    fn zig(&mut self, install: bool) -> State {
        let _ = install;
        State::Skipped("not checked on this host".into())
    }
}

/// The real machine.
struct RealHost {
    cargo: OsString,
    root: PathBuf,
}

impl RealHost {
    /// Commands run in the workspace root so that rustup applies `rust-toolchain.toml`.
    /// `cargo` is the cargo that runs this xtask.
    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command =
            if program == "cargo" { Command::new(&self.cargo) } else { Command::new(program) };
        command.args(args).current_dir(&self.root).stdin(Stdio::null());
        command
    }
}

impl Host for RealHost {
    fn probe(&mut self, program: &str, args: &[&str]) -> Option<String> {
        let output = self.command(program, args).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn install(&mut self, program: &str, args: &[&str]) -> bool {
        self.command(program, args).status().is_ok_and(|status| status.success())
    }

    fn zig(&mut self, install: bool) -> State {
        let result = if install { vt::install_zig().map(Some) } else { vt::zig_status() };
        match result {
            Ok(Some(exe)) => State::Present(exe.display().to_string()),
            Ok(None) => State::Missing {
                problem: "not in the developer cache".into(),
                fix: Some(words(&["cargo", "xtask", "bootstrap"])),
            },
            Err(error) => State::Missing { problem: format!("{error:#}"), fix: None },
        }
    }
}

/// The state of one prerequisite.
#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// Installed; the text is the version or a short description.
    Present(String),
    /// Missing or wrong. `fix` is the user-level command that installs it, when there is one.
    Missing { problem: String, fix: Option<Vec<String>> },
    /// Could not be checked on this machine; the text says why.
    Skipped(String),
}

/// One prerequisite and its state.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    name: String,
    state: State,
}

impl Item {
    fn new(name: impl Into<String>, state: State) -> Self {
        Self { name: name.into(), state }
    }

    fn is_missing(&self) -> bool {
        matches!(self.state, State::Missing { .. })
    }

    /// One report line.
    fn line(&self) -> String {
        match &self.state {
            State::Present(detail) => format!("  ok       {:<32} {detail}", self.name),
            State::Skipped(reason) => format!("  skipped  {:<32} {reason}", self.name),
            State::Missing { problem, fix: Some(fix) } => {
                format!("  MISSING  {:<32} {problem}; fix: {}", self.name, fix.join(" "))
            }
            State::Missing { problem, fix: None } => {
                format!("  MISSING  {:<32} {problem}", self.name)
            }
        }
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

fn words(command: &[&str]) -> Vec<String> {
    command.iter().map(|word| word.to_string()).collect()
}

/// Checks every prerequisite that can be checked without changing the machine.
fn survey(host: &mut dyn Host, pin: &Pin) -> Vec<Item> {
    let mut items = Vec::new();
    let channel = pin.channel.as_str();

    items.push(Item::new(
        "git",
        match host.probe("git", &["--version"]) {
            Some(version) => State::Present(first_line(&version)),
            None => State::Missing {
                problem: "not found; install Git (https://git-scm.com)".into(),
                fix: None,
            },
        },
    ));

    // rustup is optional (a distribution's Rust works too), but only rustup can add
    // components and targets at user level.
    let rustup = host.probe("rustup", &["--version"]).is_some();
    let with_rustup = |command: &[&str]| rustup.then(|| words(command));

    items.push(Item::new(
        format!("rust toolchain {channel}"),
        match host.probe("rustc", &["--version"]) {
            Some(version) if rustc_matches(&version, channel) => State::Present(first_line(&version)),
            Some(version) => State::Missing {
                problem: format!(
                    "found `{}`; use rustup (https://rustup.rs) so that rust-toolchain.toml applies, \
                     and remove any toolchain override",
                    first_line(&version)
                ),
                fix: None,
            },
            None => State::Missing { problem: "rustc not found; install rustup (https://rustup.rs)".into(), fix: None },
        },
    ));

    for component in &pin.components {
        let version = match component.as_str() {
            "rustfmt" => host.probe("cargo", &["fmt", "--version"]),
            "clippy" => host.probe("cargo", &["clippy", "--version"]),
            other => host
                .probe("rustup", &["component", "list", "--installed", "--toolchain", channel])
                .and_then(|list| {
                    list.lines().find(|line| line.starts_with(other)).map(str::to_string)
                }),
        };
        items.push(Item::new(
            format!("component {component}"),
            match version {
                Some(version) => State::Present(first_line(&version)),
                None => State::Missing {
                    problem: "not installed".into(),
                    fix: with_rustup(&[
                        "rustup",
                        "component",
                        "add",
                        component.as_str(),
                        "--toolchain",
                        channel,
                    ]),
                },
            },
        ));
    }

    // Cross targets are used for `cargo check --target …` only (ADR-109).
    let installed_targets = if rustup {
        host.probe("rustup", &["target", "list", "--installed", "--toolchain", channel])
    } else {
        None
    };
    for target in &pin.targets {
        let state = if !rustup {
            State::Skipped("rustup not found; needed only for cross-target checks".into())
        } else if installed_targets
            .as_deref()
            .is_some_and(|list| list.lines().any(|line| line.trim() == target))
        {
            State::Present("installed".into())
        } else {
            State::Missing {
                problem: "not installed".into(),
                fix: with_rustup(&[
                    "rustup",
                    "target",
                    "add",
                    target.as_str(),
                    "--toolchain",
                    channel,
                ]),
            }
        };
        items.push(Item::new(format!("target {target}"), state));
    }

    for &(tool, subcommand) in CARGO_TOOLS {
        items.push(Item::new(
            tool,
            match host.probe("cargo", &[subcommand, "--version"]) {
                Some(version) => State::Present(first_line(&version)),
                None => State::Missing {
                    problem: "not installed".into(),
                    fix: Some(words(&["cargo", "install", "--locked", tool])),
                },
            },
        ));
    }
    items
}

/// The prerequisites bootstrap cannot install, for the operating system `os`
/// (`std::env::consts::OS`).
fn platform_notes(os: &str) -> Vec<String> {
    match os {
        "windows" => vec![
            "Windows needs the Visual Studio Build Tools (or Visual Studio) with the \"Desktop \
             development with C++\" workload: the MSVC compiler and a Windows 10/11 SDK. Its \
             installer needs elevation once; bootstrap does not run it."
                .to_string(),
            "Then fetch the pinned ConPTY build: cargo xtask conpty".to_string(),
        ],
        "macos" => {
            vec!["macOS needs the Xcode Command Line Tools: xcode-select --install".to_string()]
        }
        "linux" => vec![
            format!(
                "Linux needs a C toolchain. Debian/Ubuntu: sudo apt-get install -y {}",
                LINUX_BUILD_APT.join(" ")
            ),
            format!(
                "The GUI crates (console-ui, console) also need GPUI's system packages. \
                 Debian/Ubuntu: sudo apt-get install -y {}",
                LINUX_GUI_APT.join(" ")
            ),
            "Other distributions: see script/linux in the pinned Zed revision (ADR-016)."
                .to_string(),
        ],
        other => vec![format!(
            "`{other}` is not a supported development platform; Windows, Linux, and macOS are (ADR-109)."
        )],
    }
}

/// Surveys the machine, installs what is missing unless `check_only`, and prints the report.
/// Returns the number of prerequisites that are still missing.
fn bootstrap(
    host: &mut dyn Host,
    pin: &Pin,
    os: &str,
    check_only: bool,
    out: &mut dyn Write,
) -> io::Result<usize> {
    let mut items = survey(host, pin);
    if !check_only {
        let mut fixes: Vec<Vec<String>> = Vec::new();
        for item in &items {
            if let State::Missing { fix: Some(fix), .. } = &item.state
                && !fixes.contains(fix)
            {
                fixes.push(fix.clone());
            }
        }
        for fix in &fixes {
            let Some((program, args)) = fix.split_first() else { continue };
            writeln!(out, "bootstrap: running `{}`", fix.join(" "))?;
            out.flush()?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if !host.install(program, &args) {
                writeln!(out, "bootstrap: `{}` failed", fix.join(" "))?;
            }
        }
        if !fixes.is_empty() {
            items = survey(host, pin);
        }
    }
    items
        .push(Item::new(format!("zig {} (libghostty-vt)", vt::ZIG_VERSION), host.zig(!check_only)));

    writeln!(out, "bootstrap: prerequisites")?;
    for item in &items {
        writeln!(out, "{}", item.line())?;
    }
    writeln!(out, "bootstrap: not installed by this command")?;
    for note in platform_notes(os) {
        writeln!(out, "  note     {note}")?;
    }

    let missing = items.iter().filter(|item| item.is_missing()).count();
    match (missing, check_only) {
        (0, _) => writeln!(out, "bootstrap: ok, everything this command manages is present")?,
        (_, true) => {
            writeln!(out, "bootstrap: {missing} item(s) missing; run `cargo xtask bootstrap`")?
        }
        (_, false) => {
            writeln!(out, "bootstrap: {missing} item(s) still missing; see the lines above")?
        }
    }
    Ok(missing)
}

/// Runs `cargo xtask bootstrap`.
pub fn run(args: Args) -> anyhow::Result<()> {
    let root = hygiene::workspace_root();
    let pin_file = root.join("rust-toolchain.toml");
    let text = fs::read_to_string(&pin_file)
        .with_context(|| format!("cannot read {}", pin_file.display()))?;
    let pin = Pin::parse(&text)?;
    let mut host = RealHost { cargo: hygiene::cargo(), root };
    let missing = bootstrap(&mut host, &pin, std::env::consts::OS, args.check, &mut io::stdout())?;
    if missing > 0 {
        bail!("bootstrap: {missing} item(s) missing");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const NEXTEST_PROBE: &str = "cargo nextest --version";
    const NEXTEST_INSTALL: &str = "cargo install --locked cargo-nextest";
    const DENY_PROBE: &str = "cargo deny --version";
    const DENY_INSTALL: &str = "cargo install --locked cargo-deny";
    const TARGETS_PROBE: &str = "rustup target list --installed --toolchain 1.97.1";

    fn pin() -> Pin {
        Pin {
            channel: "1.97.1".to_string(),
            components: vec!["rustfmt".to_string(), "clippy".to_string()],
            targets: vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string(),
            ],
        }
    }

    /// A scripted machine: `present` maps a command line to its output; `installs` maps an
    /// install command line to the probes it makes succeed.
    #[derive(Default)]
    struct FakeHost {
        present: BTreeMap<String, String>,
        installs: BTreeMap<String, Vec<(String, String)>>,
        installed: Vec<String>,
        programs: Vec<String>,
    }

    fn command_line(program: &str, args: &[&str]) -> String {
        std::iter::once(program).chain(args.iter().copied()).collect::<Vec<_>>().join(" ")
    }

    impl Host for FakeHost {
        fn probe(&mut self, program: &str, args: &[&str]) -> Option<String> {
            self.programs.push(program.to_string());
            self.present.get(&command_line(program, args)).cloned()
        }

        fn install(&mut self, program: &str, args: &[&str]) -> bool {
            self.programs.push(program.to_string());
            let line = command_line(program, args);
            self.installed.push(line.clone());
            let Some(effects) = self.installs.get(&line).cloned() else { return false };
            self.present.extend(effects);
            true
        }
    }

    impl FakeHost {
        /// A machine with everything installed.
        fn complete() -> Self {
            let mut host = FakeHost::default();
            for (line, output) in [
                ("git --version", "git version 2.51.0.windows.1\n"),
                ("rustup --version", "rustup 1.28.2 (e4f3ad6f8 2025-04-28)\n"),
                ("rustc --version", "rustc 1.97.1 (8bab26f4f 2026-07-14)\n"),
                ("cargo fmt --version", "rustfmt 1.8.0-stable (8bab26f4f 2026-07-14)\n"),
                ("cargo clippy --version", "clippy 0.1.97 (8bab26f4f 2026-07-14)\n"),
                (
                    TARGETS_PROBE,
                    "aarch64-apple-darwin\nx86_64-pc-windows-msvc\nx86_64-unknown-linux-gnu\n",
                ),
                (NEXTEST_PROBE, "cargo-nextest 0.9.152 (26ebeda79 2026-11-13)\nrelease: 0.9.152\n"),
                (DENY_PROBE, "cargo-deny 0.20.2\n"),
            ] {
                host.present.insert(line.to_string(), output.to_string());
            }
            host
        }

        fn without(mut self, line: &str) -> Self {
            self.present.remove(line);
            self
        }

        fn installable(mut self, install: &str, probe: &str, output: &str) -> Self {
            self.installs
                .entry(install.to_string())
                .or_default()
                .push((probe.to_string(), output.to_string()));
            self
        }
    }

    /// Runs bootstrap on a fake machine. Returns the number of missing items and the report
    /// with runs of spaces collapsed, so that the tests do not depend on column widths.
    fn run_on(host: &mut FakeHost, os: &str, check_only: bool) -> (usize, String) {
        let mut out = Vec::new();
        let missing = bootstrap(host, &pin(), os, check_only, &mut out)
            .expect("writing to a Vec cannot fail");
        let text = String::from_utf8(out).expect("the report is UTF-8");
        let lines: Vec<String> = text
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        (missing, lines.join("\n"))
    }

    #[test]
    fn the_real_toolchain_file_is_parsed() {
        let path = hygiene::workspace_root().join("rust-toolchain.toml");
        let pin = Pin::parse(&fs::read_to_string(path).expect("rust-toolchain.toml exists"))
            .expect("valid file");
        assert!(
            pin.channel.starts_with(|c: char| c.is_ascii_digit()),
            "a pinned version: {}",
            pin.channel
        );
        assert!(
            pin.components.iter().any(|c| c == "rustfmt")
                && pin.components.iter().any(|c| c == "clippy")
        );
    }

    #[test]
    fn toolchain_files_are_parsed_and_bad_ones_rejected() {
        let text = "[toolchain]\nchannel = \"1.97.1\"\ncomponents = [\n  \"rustfmt\",\n  \"clippy\",\n]\ntargets = [\"x86_64-unknown-linux-gnu\", \"aarch64-apple-darwin\"]\n";
        assert_eq!(Pin::parse(text).expect("valid file"), pin());
        let minimal = Pin::parse("[toolchain]\nchannel = \"stable\"\n").expect("valid file");
        assert_eq!((minimal.components.len(), minimal.targets.len()), (0, 0));
        assert!(Pin::parse("channel = \"1.97.1\"\n").is_err(), "no [toolchain] table");
        assert!(Pin::parse("[toolchain]\nprofile = \"minimal\"\n").is_err(), "no channel");
        assert!(Pin::parse("[toolchain\n").is_err(), "not TOML");
    }

    #[test]
    fn rustc_versions_are_compared_with_the_pinned_channel() {
        assert!(rustc_matches("rustc 1.97.1 (8bab26f4f 2026-07-14)", "1.97.1"));
        assert!(rustc_matches("rustc 1.97.1 (8bab26f4f 2026-07-14)", "1.97"));
        assert!(!rustc_matches("rustc 1.97.10 (8bab26f4f 2026-07-14)", "1.97.1"));
        assert!(!rustc_matches("rustc 1.98.0 (0123456 2026-08-25)", "1.97.1"));
        assert!(!rustc_matches("rustc 1.97.1-nightly (0123456 2026-05-01)", "1.97.1"));
        assert!(rustc_matches("rustc 1.98.0 (0123456 2026-08-25)", "stable"));
        assert!(!rustc_matches("rustc 1.99.0-nightly (0123456 2026-09-01)", "stable"));
        assert!(rustc_matches("rustc 1.99.0-nightly (0123456 2026-09-01)", "nightly-2026-09-01"));
        assert!(rustc_matches("rustc 1.98.0-beta.3 (0123456 2026-08-01)", "beta"));
        assert!(!rustc_matches("", "1.97.1"));
    }

    #[test]
    fn a_complete_machine_passes_and_nothing_is_installed() {
        for check_only in [true, false] {
            let mut host = FakeHost::complete();
            let (missing, text) = run_on(&mut host, "windows", check_only);
            assert_eq!(missing, 0, "{text}");
            assert!(host.installed.is_empty(), "{:?}", host.installed);
            assert!(!text.contains("MISSING"), "{text}");
            for expected in [
                "ok git git version 2.51.0.windows.1",
                "ok rust toolchain 1.97.1 rustc 1.97.1 (8bab26f4f 2026-07-14)",
                "ok component rustfmt rustfmt 1.8.0-stable",
                "ok component clippy clippy 0.1.97",
                "ok target x86_64-unknown-linux-gnu installed",
                "ok target aarch64-apple-darwin installed",
                "ok cargo-nextest cargo-nextest 0.9.152",
                "ok cargo-deny cargo-deny 0.20.2",
                "bootstrap: ok, everything this command manages is present",
            ] {
                assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
            }
        }
    }

    #[test]
    fn check_reports_missing_tools_and_installs_nothing() {
        let mut host = FakeHost::complete().without(NEXTEST_PROBE).without(DENY_PROBE).installable(
            NEXTEST_INSTALL,
            NEXTEST_PROBE,
            "cargo-nextest 0.9.152\n",
        );
        let (missing, text) = run_on(&mut host, "linux", true);
        assert_eq!(missing, 2, "{text}");
        assert!(host.installed.is_empty(), "--check must not install: {:?}", host.installed);
        assert!(
            text.contains(
                "MISSING cargo-nextest not installed; fix: cargo install --locked cargo-nextest"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "MISSING cargo-deny not installed; fix: cargo install --locked cargo-deny"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("bootstrap: 2 item(s) missing; run `cargo xtask bootstrap`"),
            "{text}"
        );
    }

    #[test]
    fn missing_tools_are_installed_with_cargo_install_locked() {
        let mut host = FakeHost::complete()
            .without(NEXTEST_PROBE)
            .without(DENY_PROBE)
            .installable(NEXTEST_INSTALL, NEXTEST_PROBE, "cargo-nextest 0.9.152\n")
            .installable(DENY_INSTALL, DENY_PROBE, "cargo-deny 0.20.2\n");
        let (missing, text) = run_on(&mut host, "macos", false);
        assert_eq!(host.installed, [NEXTEST_INSTALL, DENY_INSTALL]);
        assert_eq!(missing, 0, "{text}");
        assert!(
            text.contains("bootstrap: running `cargo install --locked cargo-nextest`"),
            "{text}"
        );
        assert!(text.contains("ok cargo-deny cargo-deny 0.20.2"), "{text}");
    }

    #[test]
    fn a_failed_install_is_reported_and_fails_bootstrap() {
        let mut host = FakeHost::complete().without(DENY_PROBE);
        let (missing, text) = run_on(&mut host, "linux", false);
        assert_eq!(host.installed, [DENY_INSTALL]);
        assert_eq!(missing, 1, "{text}");
        assert!(text.contains("bootstrap: `cargo install --locked cargo-deny` failed"), "{text}");
        assert!(
            text.ends_with("bootstrap: 1 item(s) still missing; see the lines above"),
            "{text}"
        );
    }

    #[test]
    fn missing_components_and_targets_are_added_through_rustup() {
        let targets_after =
            "aarch64-apple-darwin\nx86_64-pc-windows-msvc\nx86_64-unknown-linux-gnu\n";
        let mut host = FakeHost::complete()
            .without("cargo clippy --version")
            .without(TARGETS_PROBE)
            .installable(
                "rustup component add clippy --toolchain 1.97.1",
                "cargo clippy --version",
                "clippy 0.1.97\n",
            )
            .installable(
                "rustup target add x86_64-unknown-linux-gnu --toolchain 1.97.1",
                TARGETS_PROBE,
                targets_after,
            )
            .installable(
                "rustup target add aarch64-apple-darwin --toolchain 1.97.1",
                TARGETS_PROBE,
                targets_after,
            );
        let (missing, text) = run_on(&mut host, "windows", false);
        assert_eq!(
            host.installed,
            [
                "rustup component add clippy --toolchain 1.97.1",
                "rustup target add x86_64-unknown-linux-gnu --toolchain 1.97.1",
                "rustup target add aarch64-apple-darwin --toolchain 1.97.1",
            ]
        );
        assert_eq!(missing, 0, "{text}");
    }

    #[test]
    fn without_rustup_targets_are_skipped_and_components_have_no_fix() {
        let mut host = FakeHost::complete()
            .without("rustup --version")
            .without(TARGETS_PROBE)
            .without("cargo fmt --version");
        let (missing, text) = run_on(&mut host, "linux", false);
        assert_eq!(missing, 1, "{text}");
        assert!(host.installed.is_empty(), "{:?}", host.installed);
        assert!(text.contains("MISSING component rustfmt not installed\n"), "{text}");
        assert!(text.contains("skipped target aarch64-apple-darwin rustup not found"), "{text}");
    }

    #[test]
    fn a_wrong_or_absent_toolchain_is_missing_without_a_fix() {
        let mut host = FakeHost::complete();
        host.present.insert(
            "rustc --version".to_string(),
            "rustc 1.90.0 (1159e78c4 2025-09-14)\n".to_string(),
        );
        let (missing, text) = run_on(&mut host, "windows", false);
        assert_eq!(missing, 1, "{text}");
        assert!(host.installed.is_empty());
        assert!(
            text.contains(
                "MISSING rust toolchain 1.97.1 found `rustc 1.90.0 (1159e78c4 2025-09-14)`"
            ),
            "{text}"
        );

        let mut host = FakeHost::complete().without("rustc --version").without("git --version");
        let (missing, text) = run_on(&mut host, "windows", true);
        assert_eq!(missing, 2, "{text}");
        assert!(
            text.contains("rustc not found; install rustup") && text.contains("install Git"),
            "{text}"
        );
    }

    #[test]
    fn platform_prerequisites_are_printed_per_operating_system() {
        let windows = platform_notes("windows").join("\n");
        assert!(
            windows.contains("Visual Studio Build Tools") && windows.contains("Windows 10/11 SDK")
        );
        assert!(windows.contains("cargo xtask conpty"));
        assert!(platform_notes("macos").join("\n").contains("xcode-select --install"));
        let linux = platform_notes("linux").join("\n");
        assert!(linux.contains("build-essential"));
        for package in LINUX_GUI_APT {
            assert!(linux.contains(package), "{package}");
        }
        assert!(
            platform_notes("freebsd").join("\n").contains("not a supported development platform")
        );

        let (_, text) = run_on(&mut FakeHost::complete(), "macos", true);
        assert!(text.contains("note macOS needs the Xcode Command Line Tools"), "{text}");
    }

    #[test]
    fn bootstrap_runs_only_user_level_programs() {
        // Everything missing, install mode: the widest set of commands bootstrap can run.
        let mut host = FakeHost::default();
        host.present.insert("rustup --version".to_string(), "rustup 1.28.2\n".to_string());
        let (missing, _) = run_on(&mut host, "windows", false);
        assert!(missing > 0);
        assert!(!host.installed.is_empty());
        for program in &host.programs {
            assert!(
                ["git", "rustc", "rustup", "cargo"].contains(&program.as_str()),
                "unexpected program {program}"
            );
        }
        for line in &host.installed {
            let user_level = line.starts_with("cargo install --locked ")
                || line.starts_with("rustup component add ")
                || line.starts_with("rustup target add ");
            assert!(user_level, "not a user-level install: {line}");
            assert!(
                !line.to_ascii_lowercase().contains("path"),
                "bootstrap never edits PATH: {line}"
            );
        }
    }

    #[test]
    fn the_ci_workflow_installs_the_same_linux_packages() {
        let workflow = hygiene::workspace_root().join(".github/workflows/ci.yml");
        let text = fs::read_to_string(&workflow).expect("the CI workflow exists");
        for package in LINUX_GUI_APT {
            assert!(text.contains(package), "{} does not install {package}", workflow.display());
        }
    }
}
