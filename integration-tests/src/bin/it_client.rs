//! The helper client of the integration harness: a real client in a process of its own that
//! follows a `ClientScript` (spec §14.1 "Multiplexer", §14.3 Spike C).
//!
//! `it-client sweep` asks daemons that a killed test run left behind to stop.

fn main() {
    // What every Console launcher does first (spec §6.7; WP M0-02): this process may start
    // the daemon, and from inside a job object that needs the broker helper.
    if let Some(code) = console_platform::spawn::broker_helper_main() {
        std::process::exit(code);
    }
    std::process::exit(console_integration_tests::script::helper_main());
}
