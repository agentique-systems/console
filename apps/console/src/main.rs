//! `console`: the GPUI desktop application and CLI entry point (spec §6.1).
//!
//! The GUI is a client of the per-user daemon. It owns no PTY and no process: closing the
//! window or quitting this program terminates nothing (spec §4.5).

use anyhow::Context as _;
use clap::Parser;
use console_protocol::Channel;
use console_ui::AppOptions;

/// Console: a terminal-born development environment.
#[derive(Debug, Parser)]
#[command(name = "console", version, about)]
struct Cli {
    /// Release channel whose daemon this window belongs to (spec §6.7).
    #[arg(long, value_name = "NAME", default_value_t = Channel::stable())]
    channel: Channel,
}

impl From<Cli> for AppOptions {
    fn from(cli: Cli) -> Self {
        Self { channel: cli.channel }
    }
}

fn main() -> anyhow::Result<()> {
    let options = AppOptions::from(Cli::parse());
    console_ui::run(options).context("Console could not start its window")
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;
    use clap::error::ErrorKind;

    use super::*;

    fn options(args: &[&str]) -> Result<AppOptions, clap::Error> {
        Cli::try_parse_from(args).map(AppOptions::from)
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn channel_defaults_to_stable() {
        assert_eq!(options(&["console"]).unwrap().channel, Channel::stable());
    }

    #[test]
    fn channel_flag_selects_the_channel() {
        let preview = options(&["console", "--channel", "preview"]).unwrap();
        assert_eq!(preview.channel, Channel::preview());

        let custom = options(&["console", "--channel=t-01j9z3k7"]).unwrap();
        assert_eq!(custom.channel.as_str(), "t-01j9z3k7");
    }

    #[test]
    fn invalid_channel_is_rejected() {
        for bad in ["", "Dev", "a/b", "..", "-dev"] {
            let error = options(&["console", &format!("--channel={bad}")]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ValueValidation, "{bad:?}");
        }
    }

    #[test]
    fn unknown_arguments_are_rejected() {
        let error = options(&["console", "--no-such-flag"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }
}
