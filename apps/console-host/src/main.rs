//! `console-host`: the session host of one kernel session (spec §6.1, §6.3). See the library
//! documentation of `console_host` for what it does.
//!
//! ```text
//! console-host --channel <channel> --kernel-session <id> [--registry-dir <dir>]
//!              [--integration-dir <dir>] [--hello-timeout-ms <ms>]
//!              [--foreground] [--log-level <level>]
//! ```
//!
//! The daemon starts it detached (`consoled::hosts::spawn_host`); its log is its standard
//! error, which the daemon points at a file. `--foreground` is for running it under a debugger
//! from a terminal (spec §13.5): it logs at debug level unless told otherwise, and Ctrl-C (or
//! closing the terminal) ends the kernel and the host.
//!
//! Exit codes: 0 when the session ended, 1 when the host could not start (endpoint taken,
//! registry not writable, its build directory removed), 2 for a bad command line.
//!
//! Started from a versioned build directory (spec §6.8, `console_platform::builds`), the host
//! holds that build in use for as long as it runs, so no newer build removes the binaries of a
//! host whose kernel lives on.

use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

use clap::Parser;
use console_domain::ids::KernelSessionId;
use console_host::{HostOptions, run};
use console_platform::builds;
use console_platform::control::{CLOSE_GRACE, ControlEvent, ControlHandler};
use console_platform::registry::default_registry_dir;
use console_protocol::Channel;
use tracing_subscriber::filter::LevelFilter;

/// The session host of one kernel session (spec §6.3).
#[derive(Debug, Parser)]
#[command(name = "console-host", version)]
struct Cli {
    /// The release channel of the daemon that starts this host.
    #[arg(long)]
    channel: String,
    /// The kernel session this host serves.
    #[arg(long)]
    kernel_session: String,
    /// Where to register; default: the channel's registry directory.
    #[arg(long)]
    registry_dir: Option<PathBuf>,
    /// Below which the kernels' integration files go, in a directory per version; default: the
    /// channel's data directory.
    #[arg(long)]
    integration_dir: Option<PathBuf>,
    /// How long a Full-level kernel has to become ready, and a Prompt-level shell to show its
    /// first prompt, before the session falls back (Prompt, then Raw level), in milliseconds
    /// *(tunable)*.
    #[arg(long)]
    hello_timeout_ms: Option<u64>,
    /// Stay attached to this terminal, for a debugger; Ctrl-C ends the kernel and the host.
    #[arg(long)]
    foreground: bool,
    /// Log level: error, warn, info, debug, or trace. Default: info, or debug in the
    /// foreground.
    #[arg(long)]
    log_level: Option<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let level = cli
        .log_level
        .as_deref()
        .map(LevelFilter::from_str)
        .unwrap_or(Ok(if cli.foreground { LevelFilter::DEBUG } else { LevelFilter::INFO }));
    let Ok(level) = level else {
        eprintln!("console-host: --log-level must be error, warn, info, debug, or trace");
        return ExitCode::from(2);
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_max_level(level)
        .init();

    let channel = match Channel::new(cli.channel) {
        Ok(channel) => channel,
        Err(error) => {
            eprintln!("console-host: --channel: {error}");
            return ExitCode::from(2);
        }
    };
    let Ok(kernel_session) = KernelSessionId::from_str(&cli.kernel_session) else {
        eprintln!("console-host: --kernel-session must be a UUIDv7");
        return ExitCode::from(2);
    };
    // Held until the host exits (spec §6.8: no binary a running process uses is removed).
    let _build = match builds::hold_current() {
        Ok(build) => build,
        Err(error) => {
            tracing::error!(%error, "the host's build was removed while it started");
            return ExitCode::from(1);
        }
    };
    let registry_dir = match cli.registry_dir {
        Some(dir) => dir,
        None => match default_registry_dir(&channel) {
            Ok(dir) => dir,
            Err(error) => {
                tracing::error!(%error, "no registry directory");
                return ExitCode::from(1);
            }
        },
    };

    // Requests of the OS to stop (spec §6.7): a detached host has no console and gets none
    // on Windows; a foreground one ends its kernel and exits. On Windows `Close` and
    // `Terminate` end the process when the callback returns, so it waits while the loop ends
    // the kernel (the process exits from `main` before the wait is over).
    let (stop, shutdown) = tokio::sync::mpsc::unbounded_channel();
    let handler = ControlHandler::install(move |event: ControlEvent| {
        tracing::info!(?event, "stop requested");
        let _ = stop.send(());
        if matches!(event, ControlEvent::Close | ControlEvent::Terminate) {
            std::thread::sleep(CLOSE_GRACE.saturating_sub(std::time::Duration::from_secs(1)));
        }
    });
    if let Err(error) = &handler {
        tracing::warn!(%error, "no handler for stop requests");
    }

    let options = HostOptions {
        integration_dir: cli.integration_dir,
        hello_timeout: cli.hello_timeout_ms.map(std::time::Duration::from_millis),
        ..HostOptions::new(channel, kernel_session, registry_dir)
    };
    let result = run(&options, shutdown);
    drop(handler);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "the session host could not run");
            ExitCode::from(1)
        }
    }
}
