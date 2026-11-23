//! Kernel contract tests (spec §15.1, §4.4, §19.2 Spike K): the same suite for every shell,
//! against a real shell in a real pseudoterminal with its kernel channel.
//!
//! A shell that is not installed, or a pseudoterminal backend that is not available (the
//! pinned ConPTY on Windows), makes each of its tests print `SKIP …` and pass without testing
//! anything. Run with `--no-capture` to see the skips and the measurements.

mod dialect;
mod fishprobe;
mod harness;
mod msys;
mod probe;
mod prompt;
mod suite;
mod tools;

/// Instantiates every test of the suite for the shell that `$find` finds.
macro_rules! contract {
    ($module:ident, $find:expr) => {
        mod $module {
            use crate::harness::{Shell, backend};
            use crate::suite;

            fn under_test() -> Option<(Shell, console_pty::PtyBackend)> {
                let shell: Option<Shell> = $find;
                Some((shell?, backend()?))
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
                an_interrupt_abandons_a_slow_completion,
                history,
                psreadline_history_gets_every_run,
                psreadline_history_lock_is_psreadlines_own,
                background_output_belongs_to_no_run,
                multi_line_commands,
                nothing_secret_in_environments_or_command_lines,
                a_marker_with_a_wrong_token_is_no_boundary,
                programs_the_shell_starts_and_the_channel,
                programs_cannot_reach_the_channel,
                code_page_is_utf8_in_every_run,
                incomplete_and_empty_text,
                interrupt_at_the_end_of_a_run,
                the_loop_survives_runs_that_replace_its_parts,
                user_traps_and_the_channel,
                text_round_trips_exactly,
                user_hook_output_belongs_to_the_run,
                a_run_that_sets_the_prompt,
                bash_preexec_sees_each_run,
                prompt_frameworks,
                heavy_and_strict_bash_configuration,
                execution_policies,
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

contract!(pwsh, Shell::find(console_kernel::ShellKind::Pwsh));
contract!(powershell, Shell::find(console_kernel::ShellKind::WindowsPowerShell));
contract!(bash, Shell::find(console_kernel::ShellKind::Bash));
contract!(zsh, Shell::find(console_kernel::ShellKind::Zsh));
contract!(fish, Shell::find(console_kernel::ShellKind::Fish));
// Test only: `kernel.bash` on Git Bash, with the channel carried by a relay (not a product
// path; Git Bash itself runs at Prompt level). Evidence for the bash kernel's logic.
contract!(msys_bash_test_relay, Shell::git_bash_through_test_relay());
