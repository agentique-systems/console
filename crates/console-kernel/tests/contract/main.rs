//! Kernel contract tests (spec §15.1, §4.4, §19.2 Spike K): the same suite for every shell,
//! against a real shell in a real pseudoterminal with its kernel channel.
//!
//! A shell that is not installed, or a pseudoterminal backend that is not available (the
//! pinned ConPTY on Windows), makes each of its tests print `SKIP …` and pass without testing
//! anything. Run with `--no-capture` to see the skips and the measurements.

mod dialect;
mod harness;
mod msys;
mod suite;

/// Instantiates every test of the suite for one shell.
macro_rules! contract {
    ($module:ident, $kind:expr) => {
        mod $module {
            use crate::harness::{Shell, backend};
            use crate::suite;

            fn under_test() -> Option<(Shell, console_pty::PtyBackend)> {
                let shell = Shell::find($kind)?;
                Some((shell, backend()?))
            }

            contract!(@tests
                startup_output_and_profiles,
                markers_enclose_exactly_the_output,
                definitions_persist_across_runs,
                directory_and_environment_persist,
                exit_statuses,
                type_ahead_is_discarded_and_counted,
                interrupt_returns_to_the_loop_with_state_intact,
                exit_ends_the_session,
                exec_ends_the_session,
                completion_through_the_shells_system,
                history,
                known_gap_psreadline_history_is_not_updated,
                background_output_belongs_to_no_run,
                multi_line_commands,
                nothing_secret_in_environments_or_command_lines,
                a_marker_with_a_wrong_token_is_no_boundary,
                programs_the_shell_starts_and_the_channel,
                code_page_is_utf8_in_every_run,
                optional_requests,
                real_configuration_starts,
                m05_submit_to_running
            );
        }
    };
    (@tests $($test:ident),* $(,)?) => {
        $(
            #[test]
            fn $test() {
                if let Some((shell, backend)) = under_test() {
                    suite::$test(&shell, &backend);
                }
            }
        )*
    };
}

contract!(pwsh, console_kernel::ShellKind::Pwsh);
contract!(powershell, console_kernel::ShellKind::WindowsPowerShell);
contract!(bash, console_kernel::ShellKind::Bash);
contract!(zsh, console_kernel::ShellKind::Zsh);
contract!(fish, console_kernel::ShellKind::Fish);
